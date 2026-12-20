//! Audio clip, MIDI clip, warp marker, fade, note, and MPE expression IR types.
//!
//! Owns [`AlsAudioClip`], [`AlsMidiClip`], and their nested timing/warp/fade/note structures.

use crate::ir::automation::AlsAutomationEnvelope;
use crate::ir::{AlsFileRef, AlsScaleInfo};

/// Distinguishes audio vs MIDI clips (e.g. for dropped Session clip reporting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsClipKind {
    /// `<AudioClip>`
    Audio,
    /// `<MidiClip>`
    Midi,
}

/// Clip loop and start/end marker region (`<Loop>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsClipLoop {
    /// Whether looping is active (`<LoopOn>`).
    pub loop_on: bool,
    /// Loop start in clip beats (`<LoopStart>`).
    pub loop_start: f64,
    /// Loop end in clip beats (`<LoopEnd>`).
    pub loop_end: f64,
    /// Start marker offset relative to `loop_start` (`<StartRelative>`).
    pub start_relative: f64,
    /// Out marker (`<OutMarker>`).
    pub out_marker: f64,
    /// Hidden loop start (`<HiddenLoopStart>`).
    pub hidden_loop_start: f64,
    /// Hidden loop end (`<HiddenLoopEnd>`).
    pub hidden_loop_end: f64,
}

impl Default for AlsClipLoop {
    fn default() -> Self {
        Self {
            loop_on: false,
            loop_start: 0.0,
            loop_end: 4.0,
            start_relative: 0.0,
            out_marker: 4.0,
            hidden_loop_start: 0.0,
            hidden_loop_end: 4.0,
        }
    }
}

/// Ableton Live warp algorithm selector (`<WarpMode>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsWarpMode {
    /// `0` — Beats mode (transient slicing).
    #[default]
    Beats,
    /// `1` — Tones mode (pitch-synchronous granular).
    Tones,
    /// `2` — Texture mode (textural granular with flux).
    Texture,
    /// `3` — Re-Pitch mode (varispeed).
    RePitch,
    /// `4` — Complex mode (phase-vocoder / spectral).
    Complex,
    /// `6` — Complex Pro mode (formant-preserving spectral).
    ComplexPro,
    /// Any unrecognized numeric warp mode code.
    Unknown(i32),
}

impl AlsWarpMode {
    /// Decodes Ableton's integer `<WarpMode Value="..."/>`.
    pub fn from_raw(code: i32) -> Self {
        match code {
            0 => Self::Beats,
            1 => Self::Tones,
            2 => Self::Texture,
            3 => Self::RePitch,
            4 => Self::Complex,
            6 => Self::ComplexPro,
            other => Self::Unknown(other),
        }
    }
}

/// One warp marker mapping source audio seconds to musical clip beats (`<WarpMarker>`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsWarpMarker {
    /// Source audio position in seconds (`SecTime`).
    pub sec_time: f64,
    /// Musical clip position in beats (`BeatTime`).
    pub beat_time: f64,
}

/// Beats warp mode parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsBeatsWarpParams {
    /// Preserve subdivision (`TransientResolution`: `0`=Transients, `1`=Bar, ..., `6`=1/32).
    pub transient_resolution: i32,
    /// Tail loop mode (`TransientLoopMode`: `0`=Off, `1`=Forward, `2`=BackAndForth).
    pub transient_loop_mode: i32,
    /// Transient envelope decay (`TransientEnvelope`, `0.0..=100.0`).
    pub transient_envelope: f64,
}

impl Default for AlsBeatsWarpParams {
    fn default() -> Self {
        Self {
            transient_resolution: 6,
            transient_loop_mode: 2,
            transient_envelope: 100.0,
        }
    }
}

/// Complex Pro warp mode parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsComplexProParams {
    /// Formant preservation percentage (`ComplexProFormants`, `0.0..=100.0`).
    pub formants: f64,
    /// Spectral envelope size (`ComplexProEnvelope`, `8.0..=256.0`, default `128.0`).
    pub envelope: f64,
}

impl Default for AlsComplexProParams {
    fn default() -> Self {
        Self {
            formants: 100.0,
            envelope: 128.0,
        }
    }
}

/// Texture warp mode parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsTextureWarpParams {
    /// Grain size (`GranularityTexture`, `2.0..=263.0`, default `65.0`).
    pub grain_size: f64,
    /// Stochastic flux percentage (`FluctuationTexture`, `0.0..=100.0`, default `25.0`).
    pub flux: f64,
}

impl Default for AlsTextureWarpParams {
    fn default() -> Self {
        Self {
            grain_size: 65.0,
            flux: 25.0,
        }
    }
}

/// Tones warp mode parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsTonesWarpParams {
    /// Grain size (`GranularityTones`, `12.0..=100.0`, default `30.0`).
    pub grain_size: f64,
}

impl Default for AlsTonesWarpParams {
    fn default() -> Self {
        Self { grain_size: 30.0 }
    }
}

/// Audio clip fade lengths, curve parameters, and crossfade state (`<Fades>`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsClipFades {
    /// Fade-in length in beats (`FadeInLength`).
    pub fade_in_len: f64,
    /// Fade-out length in beats (`FadeOutLength`).
    pub fade_out_len: f64,
    /// Fade-in curve skew (`FadeInCurveSkew`, `-1.0..=1.0`).
    pub fade_in_skew: f64,
    /// Fade-in curve slope (`FadeInCurveSlope`, `-1.0..=1.0`).
    pub fade_in_slope: f64,
    /// Fade-out curve skew (`FadeOutCurveSkew`, `-1.0..=1.0`).
    pub fade_out_skew: f64,
    /// Fade-out curve slope (`FadeOutCurveSlope`, `-1.0..=1.0`).
    pub fade_out_slope: f64,
    /// Crossfade-in state (`CrossfadeInState`: `0`=None, `1`=Crossfade).
    pub crossfade_in_state: i32,
    /// Whether Live generated a default edge fade-in (`IsDefaultFadeIn`).
    pub is_default_fade_in: bool,
    /// Whether Live generated a default edge fade-out (`IsDefaultFadeOut`).
    pub is_default_fade_out: bool,
}

/// An arrangement, take-lane, or freeze audio clip (`<AudioClip>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsAudioClip {
    /// Clip XML `Id`.
    pub id: i64,
    /// Clip display name (`<Name Value="..."/>`).
    pub name: String,
    /// Arrangement placement time attribute (`Time="..."`) in beats.
    pub time: f64,
    /// Arrangement start beat (`<CurrentStart>`).
    pub current_start: f64,
    /// Arrangement end beat (`<CurrentEnd>`).
    pub current_end: f64,
    /// Loop and start/end markers (`<Loop>`).
    pub loop_region: AlsClipLoop,
    /// Whether the clip is muted/deactivated (`<Disabled>`).
    pub disabled: bool,
    /// Whether warping is active (`<IsWarped>`).
    pub is_warped: bool,
    /// Active warp mode (`<WarpMode>`).
    pub warp_mode: AlsWarpMode,
    /// Ordered warp markers (`<WarpMarkers><WarpMarker>`).
    pub warp_markers: Vec<AlsWarpMarker>,
    /// Beats mode parameters.
    pub beats_params: AlsBeatsWarpParams,
    /// Complex Pro mode parameters.
    pub complex_pro_params: AlsComplexProParams,
    /// Texture mode parameters.
    pub texture_params: AlsTextureWarpParams,
    /// Tones mode parameters.
    pub tones_params: AlsTonesWarpParams,
    /// Coarse transposition in semitones (`<PitchCoarse>`).
    pub pitch_coarse: f64,
    /// Fine detune in cents (`<PitchFine>`).
    pub pitch_fine: f64,
    /// Linear clip gain (`<SampleVolume>`, `1.0` = `0 dB`).
    pub sample_volume: f64,
    /// Whether clip fades are toggled on (`<Fade>`).
    pub fade_enabled: bool,
    /// Fade lengths and curve parameters (`<Fades>`).
    pub fades: AlsClipFades,
    /// Referenced groove `Id` (`None` when `-1`).
    pub groove_id: Option<i64>,
    /// Normalized clip colour index (`0..70`).
    pub color_index: Option<u8>,
    /// Comping take identifier (`<TakeId>`), if non-negative.
    pub take_id: Option<i64>,
    /// Audio file reference (`<SampleRef><FileRef>`).
    pub file_ref: Option<AlsFileRef>,
    /// Clip-local automation/modulation envelopes (`<Envelopes><Envelopes><ClipEnvelope>`).
    pub clip_envelopes: Vec<AlsAutomationEnvelope>,
}

impl Default for AlsAudioClip {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            time: 0.0,
            current_start: 0.0,
            current_end: 0.0,
            loop_region: AlsClipLoop::default(),
            disabled: false,
            is_warped: false,
            warp_mode: AlsWarpMode::Beats,
            warp_markers: Vec::new(),
            beats_params: AlsBeatsWarpParams::default(),
            complex_pro_params: AlsComplexProParams::default(),
            texture_params: AlsTextureWarpParams::default(),
            tones_params: AlsTonesWarpParams::default(),
            pitch_coarse: 0.0,
            pitch_fine: 0.0,
            sample_volume: 1.0,
            fade_enabled: false,
            fades: AlsClipFades::default(),
            groove_id: None,
            color_index: None,
            take_id: None,
            file_ref: None,
            clip_envelopes: Vec::new(),
        }
    }
}

/// One MIDI note event inside a `<MidiClip>` (`<KeyTrack><Notes><MidiNoteEvent>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsMidiNote {
    /// MIDI note number (`0..=127`) from the owning `<KeyTrack><MidiKey>`.
    pub key: u8,
    /// Note start time in clip beats (`Time`).
    pub time: f64,
    /// Note duration in clip beats (`Duration`).
    pub duration: f64,
    /// Note-on velocity (`0.0..=127.0`, `Velocity`).
    pub velocity: f64,
    /// Note-off release velocity (`0.0..=127.0`, `OffVelocity`, default `64.0`).
    pub off_velocity: f64,
    /// Signed random velocity deviation (`VelocityDeviation`, default `0.0`).
    pub velocity_deviation: f64,
    /// Trigger probability (`0.0..=1.0`, `Probability`, default `1.0`).
    pub probability: f64,
    /// Whether the note is active (`IsEnabled`, default `true`; `false` = muted note).
    pub is_enabled: bool,
    /// Unique per-clip note ID referenced by `PerNoteEventList/@NoteId`.
    pub note_id: i64,
}

/// One MPE expression breakpoint inside `<PerNoteEventList>` (`<PerNoteEvent>`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsPerNoteEvent {
    /// Time offset relative to the owning note's start, in clip beats (`TimeOffset`).
    pub time_offset: f64,
    /// Raw expression value (`Value`).
    pub value: f64,
    /// Optional Bezier curve control X1.
    pub curve1_x: Option<f64>,
    /// Optional Bezier curve control Y1.
    pub curve1_y: Option<f64>,
    /// Optional Bezier curve control X2.
    pub curve2_x: Option<f64>,
    /// Optional Bezier curve control Y2.
    pub curve2_y: Option<f64>,
}

/// Per-note MPE expression lane (`<PerNoteEventStore><EventLists><PerNoteEventList>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsPerNoteEventList {
    /// Target note identifier (`NoteId`), matching [`AlsMidiNote::note_id`].
    pub note_id: i64,
    /// Ableton MPE CC code (`-2` = pitch bend, `-1` = pressure, `74` = slide/timbre).
    pub cc: i32,
    /// Expression breakpoints ordered by `time_offset`.
    pub events: Vec<AlsPerNoteEvent>,
}

/// An arrangement, take-lane, or groove MIDI clip (`<MidiClip>`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsMidiClip {
    /// Clip XML `Id`.
    pub id: i64,
    /// Clip display name (`<Name Value="..."/>`).
    pub name: String,
    /// Arrangement placement time attribute (`Time="..."`) in beats.
    pub time: f64,
    /// Arrangement start beat (`<CurrentStart>`).
    pub current_start: f64,
    /// Arrangement end beat (`<CurrentEnd>`).
    pub current_end: f64,
    /// Loop and start/end markers (`<Loop>`).
    pub loop_region: AlsClipLoop,
    /// Whether the clip is muted/deactivated (`<Disabled>`).
    pub disabled: bool,
    /// Normalized clip colour index (`0..70`).
    pub color_index: Option<u8>,
    /// Referenced groove `Id` (`None` when `-1`).
    pub groove_id: Option<i64>,
    /// Comping take identifier (`<TakeId>`), if non-negative.
    pub take_id: Option<i64>,
    /// Whether scale mode is enabled on this clip (`<IsInKey>`).
    pub is_in_key: bool,
    /// Clip scale information (`<ScaleInformation>`), if present.
    pub scale: Option<AlsScaleInfo>,
    /// MIDI Bank Select MSB (`<BankSelectCoarse>`), `None` when `-1`.
    pub bank_select_coarse: Option<u8>,
    /// MIDI Bank Select LSB (`<BankSelectFine>`), `None` when `-1`.
    pub bank_select_fine: Option<u8>,
    /// MIDI Program Change (`<ProgramChange>`), `None` when `-1`.
    pub program_change: Option<u8>,
    /// All notes across all `<KeyTrack>`s in this clip.
    pub notes: Vec<AlsMidiNote>,
    /// Per-note MPE expression lists (`<PerNoteEventStore>`).
    pub per_note_events: Vec<AlsPerNoteEventList>,
    /// Clip envelopes (`MidiControllers`, parameter modulation, etc.).
    pub clip_envelopes: Vec<AlsAutomationEnvelope>,
}

impl Default for AlsMidiClip {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            time: 0.0,
            current_start: 0.0,
            current_end: 0.0,
            loop_region: AlsClipLoop::default(),
            disabled: false,
            color_index: None,
            groove_id: None,
            take_id: None,
            is_in_key: false,
            scale: None,
            bank_select_coarse: None,
            bank_select_fine: None,
            program_change: None,
            notes: Vec::new(),
            per_note_events: Vec::new(),
            clip_envelopes: Vec::new(),
        }
    }
}
