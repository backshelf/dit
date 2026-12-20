//! Automation and clip-envelope IR types (float/Bezier, bool, and enum events).
//!
//! Owns [`AlsAutomationEnvelope`] and its event variants.

/// Cubic Bezier curve control handles carried on Live 11+ `<FloatEvent>` elements.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsBezierControl {
    /// First control handle X (`CurveControl1X`, default `0.5`).
    pub c1_x: f64,
    /// First control handle Y (`CurveControl1Y`, default `0.5`).
    pub c1_y: f64,
    /// Second control handle X (`CurveControl2X`, default `0.5`).
    pub c2_x: f64,
    /// Second control handle Y (`CurveControl2Y`, default `0.5`).
    pub c2_y: f64,
}

impl AlsBezierControl {
    /// Returns `true` when any control coordinate departs meaningfully from the linear `0.5` default.
    pub fn is_curved(&self) -> bool {
        const EPS: f64 = 1e-5;
        (self.c1_x - 0.5).abs() > EPS
            || (self.c1_y - 0.5).abs() > EPS
            || (self.c2_x - 0.5).abs() > EPS
            || (self.c2_y - 0.5).abs() > EPS
    }
}

/// Floating-point automation breakpoint (`<FloatEvent>`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsFloatEvent {
    /// Event time in beats (Ableton uses sentinel `-63072000.0` for initial state).
    pub time: f64,
    /// Target parameter value at `time`.
    pub value: f64,
    /// Optional Bezier curve shaping the segment following this breakpoint.
    pub curve: Option<AlsBezierControl>,
}

/// Boolean step automation event (`<BoolEvent>`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsBoolEvent {
    /// Event time in beats.
    pub time: f64,
    /// Boolean value (`true` / `false`).
    pub value: bool,
}

/// Discrete integer/enum step automation event (`<EnumEvent>`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsEnumEvent {
    /// Event time in beats.
    pub time: f64,
    /// Integer enum value (e.g. packed time signature `201` = 4/4).
    pub value: i64,
}

/// Single event inside an [`AlsAutomationEnvelope`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AlsAutomationEvent {
    /// Continuous float breakpoint (linear or Bezier).
    Float(AlsFloatEvent),
    /// Boolean step event.
    Bool(AlsBoolEvent),
    /// Discrete enum step event.
    Enum(AlsEnumEvent),
}

impl AlsAutomationEvent {
    /// Returns the beat time of this event.
    pub fn time(&self) -> f64 {
        match self {
            Self::Float(e) => e.time,
            Self::Bool(e) => e.time,
            Self::Enum(e) => e.time,
        }
    }
}

/// An automation or clip envelope (`<AutomationEnvelope>` or `<ClipEnvelope>`).
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlsAutomationEnvelope {
    /// Envelope XML `Id`.
    pub id: i64,
    /// Forward-referenced `PointeeId` (`<EnvelopeTarget><PointeeId Value="N"/>`), resolved via
    /// [`crate::ir::AlsSet::pointee_table`].
    pub pointee_id: u64,
    /// Ordered breakpoints in this envelope.
    pub events: Vec<AlsAutomationEvent>,
}

impl AlsAutomationEnvelope {
    /// Returns `true` if this envelope has more than one breakpoint (active automation).
    pub fn is_active(&self) -> bool {
        self.events.len() > 1
    }
}
