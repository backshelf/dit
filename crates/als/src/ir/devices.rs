//! Device chain, recursive rack, drum pad, macro, plugin, and sidechain IR types.
//!
//! Owns [`AlsDevice`] and all rack/plugin/parameter structures.

use std::collections::BTreeMap;

use crate::ir::{AlsDevicePathSegment, AlsFileRef};

/// Kind of Ableton Rack (`*GroupDevice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsRackKind {
    /// `<AudioEffectGroupDevice>`
    AudioEffect,
    /// `<InstrumentGroupDevice>`
    Instrument,
    /// `<MidiEffectGroupDevice>`
    MidiEffect,
    /// `<DrumGroupDevice>`
    Drum,
}

impl AlsRackKind {
    /// Returns the Ableton XML element tag for this rack kind.
    pub fn xml_tag(self) -> &'static str {
        match self {
            Self::AudioEffect => "AudioEffectGroupDevice",
            Self::Instrument => "InstrumentGroupDevice",
            Self::MidiEffect => "MidiEffectGroupDevice",
            Self::Drum => "DrumGroupDevice",
        }
    }
}

/// Inclusive range with optional crossfade bounds (used for key, velocity, and chain-selector zones).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsZoneRange {
    /// Lower zone bound.
    pub min: i32,
    /// Upper zone bound.
    pub max: i32,
    /// Lower crossfade bound.
    pub crossfade_min: i32,
    /// Upper crossfade bound.
    pub crossfade_max: i32,
}

impl Default for AlsZoneRange {
    fn default() -> Self {
        Self {
            min: 0,
            max: 127,
            crossfade_min: 0,
            crossfade_max: 127,
        }
    }
}

/// Drum Rack pad routing metadata (`<DrumBranch><BranchInfo>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsDrumPadInfo {
    /// Incoming MIDI note number (`ReceivingNote`, `0..=127`).
    pub receiving_note: u8,
    /// Note sent to the pad's instrument (`SendingNote`, `0..=127`, default `60`).
    pub sending_note: u8,
    /// Choke group (`ChokeGroup`, `0` = none, `1..=16`).
    pub choke_group: u8,
}

impl Default for AlsDrumPadInfo {
    fn default() -> Self {
        Self {
            receiving_note: 36,
            sending_note: 60,
            choke_group: 0,
        }
    }
}

/// Mixer settings for a single rack branch (`<MixerDevice>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsRackChainMixer {
    /// Linear chain volume (`Volume/Manual`, default `1.0`).
    pub volume: f64,
    /// Chain pan (`Panorama/Manual`, `-1.0..=1.0`, default `0.0`).
    pub pan: f64,
    /// Chain speaker active (`Speaker/Manual`, `true` = audible, `false` = muted).
    pub speaker: bool,
    /// Chain solo flag (`IsSoloed`).
    pub solo: bool,
    /// Drum-pad send levels into the rack's return chains (`SendInfos/AudioBranchSendInfo`).
    pub sends: Vec<f64>,
}

impl Default for AlsRackChainMixer {
    fn default() -> Self {
        Self {
            volume: 1.0,
            pan: 0.0,
            speaker: true,
            solo: false,
            sends: Vec::new(),
        }
    }
}

/// One parallel chain or drum pad inside a rack (`<Branches/*>` or `<ReturnBranches/*>`).
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsRackChain {
    /// Branch XML `Id`.
    pub id: i64,
    /// Display name (`Name/EffectiveName` or `Name/UserName`).
    pub name: String,
    /// Normalized colour index (`0..70`), if present.
    pub color_index: Option<u8>,
    /// Chain mixer state (`MixerDevice`).
    pub mixer: AlsRackChainMixer,
    /// Chain selector zone (`BranchSelectorRange`).
    pub chain_range: Option<AlsZoneRange>,
    /// MIDI key zone (`ZoneSettings/KeyRange`).
    pub key_range: Option<AlsZoneRange>,
    /// MIDI velocity zone (`ZoneSettings/VelocityRange`).
    pub velocity_range: Option<AlsZoneRange>,
    /// Drum pad note/choke info (`BranchInfo`, present on `DrumBranch`).
    pub drum_pad: Option<AlsDrumPadInfo>,
    /// Nested device chain inside this branch (supports arbitrary recursion).
    pub devices: Vec<AlsDevice>,
}

/// One macro knob slot on a rack (`MacroControls.0..15` in Live 12, `0..63` in Live 13).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsRackMacro {
    /// Zero-based macro index.
    pub index: usize,
    /// Display name (`MacroDisplayNames.N`, defaulting to `"Macro {N+1}"`).
    pub name: String,
    /// Current manual value (`0.0..=127.0`).
    pub value: f64,
    /// Optional default value (`MacroDefaults.N`).
    pub default_value: Option<f64>,
}

/// A macro-to-parameter mapping discovered inside a rack (`<KeyMidi>` with `Channel == 16`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsMacroMapping {
    /// Zero-based macro index (`KeyMidi/NoteOrController`).
    pub macro_index: usize,
    /// Relative device path inside the rack to the target device.
    pub target_device_path: Vec<AlsDevicePathSegment>,
    /// Target device XML tag.
    pub target_device_tag: String,
    /// Target parameter path or name.
    pub target_param: String,
    /// Mapped minimum value (`MidiControllerRange/Min` or `MidiCCOnOffThresholds/Min`).
    pub min: f64,
    /// Mapped maximum value (`MidiControllerRange/Max` or `MidiCCOnOffThresholds/Max`).
    pub max: f64,
}

/// A saved rack macro variation snapshot (`<MacroVariations><MacroSnapshots><MacroSnapshot>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsMacroVariation {
    /// Snapshot XML `Id`.
    pub id: i64,
    /// Snapshot display name (`SnapshotName`).
    pub name: String,
    /// Macro values indexed by macro slot (`MacroValues.N`).
    pub values: Vec<f64>,
}

/// A hosted plugin parameter slot (`<ParameterList><PluginFloatParameter>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsPluginParam {
    /// Native plugin parameter ID (`ParameterId`: VST3 `ParamID` or AU `AudioUnitParameterID`).
    pub parameter_id: i32,
    /// Human-readable parameter name (`ParameterName`).
    pub name: String,
    /// Manual parameter value (`ParameterValue/Manual`).
    pub value: f64,
    /// Optional controller minimum (`ParameterValue/MidiControllerRange/Min`).
    pub min: Option<f64>,
    /// Optional controller maximum (`ParameterValue/MidiControllerRange/Max`).
    pub max: Option<f64>,
}

/// External sidechain input routing on a device or plugin (`<SideChain>`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsSidechain {
    /// Whether the sidechain is switched on (`OnOff/Manual`).
    pub enabled: bool,
    /// Raw Ableton routing target (e.g. `"AudioIn/Track.90/PostFxOut"`, `"AudioIn/None"`).
    pub target: String,
    /// Upper display label (`RoutedInput/Routable/UpperDisplayString`).
    pub upper_display: String,
    /// Lower display label (`RoutedInput/Routable/LowerDisplayString`).
    pub lower_display: String,
}

impl AlsSidechain {
    /// Returns `true` when the sidechain is enabled and routed to an external source.
    pub fn is_active_external(&self) -> bool {
        self.enabled && !self.target.is_empty() && self.target != "AudioIn/None"
    }
}

/// Typed value stored in a native Ableton device's parameter bag.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsParamValue {
    /// Floating-point numeric value.
    Float(f64),
    /// Boolean toggle value.
    Bool(bool),
    /// Signed integer / enum value.
    Int(i64),
    /// String value.
    String(String),
}

/// Any device node in a track or rack chain's `<Devices>` list.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsDevice {
    /// Recursive Audio Effect, Instrument, MIDI Effect, or Drum Rack.
    Rack {
        /// Device XML `Id`.
        id: i64,
        /// Rack category.
        kind: AlsRackKind,
        /// Custom user name (`UserName`), if set.
        user_name: String,
        /// `true` when `<On><Manual Value="false"/>`.
        bypassed: bool,
        /// Primary parallel chains or drum pads (`<Branches>`).
        chains: Vec<AlsRackChain>,
        /// Rack return chains (`<ReturnBranches>`, used by Drum Racks).
        return_chains: Vec<AlsRackChain>,
        /// Macro slots (16 in Live 12, up to 64 in Live 13).
        macros: Vec<AlsRackMacro>,
        /// Macro-to-parameter mappings discovered in descendant chains.
        macro_mappings: Vec<AlsMacroMapping>,
        /// Saved macro variation snapshots.
        variations: Vec<AlsMacroVariation>,
        /// Chain selector manual value (`0.0..=127.0`).
        chain_selector: f64,
        /// Number of visible macro knobs (`NumVisibleMacroControls`).
        visible_macros: usize,
    },
    /// Hosted VST3 plugin (`PluginDevice` with `Vst3PluginInfo`).
    Vst3Plugin {
        /// Device XML `Id`.
        id: i64,
        /// Custom user name (`UserName`), if set.
        user_name: String,
        /// Plugin name (`Vst3PluginInfo/Name`).
        name: String,
        /// Plugin vendor/manufacturer (`Vst3PluginInfo/Manufacturer`), if present.
        vendor: Option<String>,
        /// Four 32-bit FUID words (`Uid/Fields.0..3`).
        uid_fields: [i32; 4],
        /// Ableton VST3 `DeviceType` integer (`1`=Instrument, `2`=AudioFX, etc.).
        device_type: Option<i32>,
        /// Trimmed hex string from `Preset/Vst3Preset/ProcessorState`.
        proc_state_hex: Option<String>,
        /// Trimmed hex string from `Preset/Vst3Preset/ControllerState`.
        ctrl_state_hex: Option<String>,
        /// Exposed/automated parameters from `<ParameterList>`.
        params: Vec<AlsPluginParam>,
        /// Optional external sidechain routing.
        sidechain: Option<AlsSidechain>,
        /// `true` when `<On><Manual Value="false"/>`.
        bypassed: bool,
        /// `true` when Live marked `IsPlaceholderDevice="true"`.
        is_placeholder: bool,
    },
    /// Hosted Audio Unit plugin (`AuPluginDevice` or `PluginDevice` with `AuPluginInfo`).
    AuPlugin {
        /// Device XML `Id`.
        id: i64,
        /// Custom user name (`UserName`), if set.
        user_name: String,
        /// Plugin name (`AuPluginInfo/Name`).
        name: String,
        /// Plugin manufacturer (`AuPluginInfo/Manufacturer`), if present.
        vendor: Option<String>,
        /// Big-endian 4CC component type (`ComponentType`).
        comp_type: u32,
        /// Big-endian 4CC component subtype (`ComponentSubType`).
        comp_subtype: u32,
        /// Big-endian 4CC component manufacturer (`ComponentManufacturer`).
        comp_manu: u32,
        /// Trimmed hex string from `Preset/AuPreset/Buffer` (plist bytes).
        buffer_hex: Option<String>,
        /// Exposed/automated parameters from `<ParameterList>`.
        params: Vec<AlsPluginParam>,
        /// Optional external sidechain routing.
        sidechain: Option<AlsSidechain>,
        /// `true` when `<On><Manual Value="false"/>`.
        bypassed: bool,
        /// `true` when Live marked `IsPlaceholderDevice` or `IsUnusable`.
        is_placeholder: bool,
    },
    /// Hosted VST2 plugin (`PluginDevice` or `VstPluginDevice` with `VstPluginInfo`).
    Vst2Plugin {
        /// Device XML `Id`.
        id: i64,
        /// Custom user name (`UserName`), if set.
        user_name: String,
        /// Plugin name (`PlugName` or `Name`).
        name: String,
        /// Plugin vendor, if present.
        vendor: Option<String>,
        /// 32-bit VST2 unique ID (`UniqueId`), if present.
        unique_id: Option<i32>,
        /// Trimmed hex string from `Preset/VstPreset/Buffer`.
        buffer_hex: Option<String>,
        /// Exposed/automated parameters from `<ParameterList>`.
        params: Vec<AlsPluginParam>,
        /// Optional external sidechain routing.
        sidechain: Option<AlsSidechain>,
        /// `true` when `<On><Manual Value="false"/>`.
        bypassed: bool,
        /// `true` when Live marked `IsPlaceholderDevice`.
        is_placeholder: bool,
    },
    /// Native Ableton stock instrument, audio effect, or MIDI effect.
    Native {
        /// Device XML `Id`.
        id: i64,
        /// Original Ableton XML tag (e.g. `"GlueCompressor"`, `"Eq8"`, `"OriginalSimpler"`).
        tag: String,
        /// Custom user name (`UserName`), if set.
        user_name: String,
        /// `true` when `<On><Manual Value="false"/>`.
        bypassed: bool,
        /// Optional external sidechain routing.
        sidechain: Option<AlsSidechain>,
        /// Flattened parameter values keyed by slash-separated element path (e.g. `"Filter_Frequency"`).
        params: BTreeMap<String, AlsParamValue>,
        /// Embedded sample references (e.g. `OriginalSimpler`, `MultiSampler`, `DrumCell`, `Hybrid`).
        sample_refs: Vec<AlsFileRef>,
        /// Optional preserved XML snippet for complex subtrees.
        extra_xml: Option<Vec<u8>>,
    },
    /// Max for Live (`MxDevice*`) or unrecognized third-party/future device preserved with raw XML.
    Unknown {
        /// Device XML `Id`.
        id: i64,
        /// Original Ableton XML tag (e.g. `"MxDeviceAudioEffect"`).
        tag: String,
        /// Custom user name (`UserName`), if set.
        user_name: String,
        /// `true` when `<On><Manual Value="false"/>`.
        bypassed: bool,
        /// Any embedded file references (such as `.amxd` patch paths).
        sample_refs: Vec<AlsFileRef>,
        /// Compact serialized XML bytes of this device subtree.
        raw_xml: Vec<u8>,
    },
}

impl AlsDevice {
    /// Returns the XML element tag name representing this device.
    pub fn xml_tag(&self) -> &str {
        match self {
            Self::Rack { kind, .. } => kind.xml_tag(),
            Self::Vst3Plugin { .. } => "PluginDevice",
            Self::AuPlugin { .. } => "AuPluginDevice",
            Self::Vst2Plugin { .. } => "VstPluginDevice",
            Self::Native { tag, .. } | Self::Unknown { tag, .. } => tag.as_str(),
        }
    }

    /// Returns whether the device is bypassed (`<On><Manual Value="false"/>`).
    pub fn is_bypassed(&self) -> bool {
        match self {
            Self::Rack { bypassed, .. }
            | Self::Vst3Plugin { bypassed, .. }
            | Self::AuPlugin { bypassed, .. }
            | Self::Vst2Plugin { bypassed, .. }
            | Self::Native { bypassed, .. }
            | Self::Unknown { bypassed, .. } => *bypassed,
        }
    }

    /// Returns a human-readable display name for this device.
    pub fn display_name(&self) -> String {
        match self {
            Self::Rack {
                kind, user_name, ..
            } => {
                if !user_name.is_empty() {
                    user_name.clone()
                } else {
                    crate::schema::device_display_name(kind.xml_tag())
                }
            }
            Self::Vst3Plugin { name, .. }
            | Self::AuPlugin { name, .. }
            | Self::Vst2Plugin { name, .. } => name.clone(),
            Self::Native { tag, user_name, .. } | Self::Unknown { tag, user_name, .. } => {
                if !user_name.is_empty() {
                    user_name.clone()
                } else {
                    crate::schema::device_display_name(tag)
                }
            }
        }
    }
}
