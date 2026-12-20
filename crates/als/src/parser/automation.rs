//! Streaming parser for `<AutomationEnvelope>` and `<ClipEnvelope>` plus Pass-2 `PointeeId` resolution.
//!
//! Owns [`parse_envelope`] and [`resolve_post_pass`], handling `FloatEvent` (with Live 11+ Bezier
//! control handles), `BoolEvent`, and `EnumEvent`.

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{
    AlsAutomationEnvelope, AlsAutomationEvent, AlsBezierControl, AlsBoolEvent, AlsEnumEvent,
    AlsFloatEvent, AlsPointeeKind, AlsSet,
};
use crate::parser::stream::{AttrsExt, StreamEvent, XmlStream};

/// Parses an already-opened `<AutomationEnvelope>` or `<ClipEnvelope>` element.
pub(crate) fn parse_envelope<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    is_empty: bool,
) -> Result<AlsAutomationEnvelope, AlsError> {
    let mut env = AlsAutomationEnvelope {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        pointee_id: 0,
        events: Vec::new(),
    };
    if is_empty {
        return Ok(env);
    }

    let mut depth: usize = 1;
    let mut in_target = false;
    let mut in_events = false;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                match (depth, name.as_str()) {
                    (1, "EnvelopeTarget") => in_target = true,
                    (2, "PointeeId") if in_target => {
                        if let Some(pid) = attrs.value_u64() {
                            env.pointee_id = pid;
                        }
                    }
                    (2, "Events") => in_events = true,
                    (3, _) if in_events => {
                        if let Some(ev) = parse_event(&name, &attrs) {
                            env.events.push(ev);
                        }
                    }
                    _ => {}
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => match (depth, name.as_str()) {
                (2, "PointeeId") if in_target => {
                    if let Some(pid) = attrs.value_u64() {
                        env.pointee_id = pid;
                    }
                }
                (3, _) if in_events => {
                    if let Some(ev) = parse_event(&name, &attrs) {
                        env.events.push(ev);
                    }
                }
                _ => {}
            },
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "EnvelopeTarget" {
                    in_target = false;
                } else if depth == 2 && name == "Events" {
                    in_events = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside automation envelope".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(env)
}

fn parse_event(tag: &str, attrs: &[(String, String)]) -> Option<AlsAutomationEvent> {
    let time = attrs.attr_f64("Time")?;
    match tag {
        "FloatEvent" => {
            let value = attrs.attr_f64("Value")?;
            let curve = parse_bezier_control(attrs);
            Some(AlsAutomationEvent::Float(AlsFloatEvent {
                time,
                value,
                curve,
            }))
        }
        "BoolEvent" => {
            let value = attrs.attr_bool("Value")?;
            Some(AlsAutomationEvent::Bool(AlsBoolEvent { time, value }))
        }
        "EnumEvent" => {
            let value = attrs.attr_i64("Value")?;
            Some(AlsAutomationEvent::Enum(AlsEnumEvent { time, value }))
        }
        _ => None,
    }
}

fn parse_bezier_control(attrs: &[(String, String)]) -> Option<AlsBezierControl> {
    let c1_x = attrs.attr_f64("CurveControl1X");
    let c1_y = attrs.attr_f64("CurveControl1Y");
    let c2_x = attrs.attr_f64("CurveControl2X");
    let c2_y = attrs.attr_f64("CurveControl2Y");
    if c1_x.is_none() && c1_y.is_none() && c2_x.is_none() && c2_y.is_none() {
        return None;
    }
    let ctrl = AlsBezierControl {
        c1_x: c1_x.unwrap_or(0.5),
        c1_y: c1_y.unwrap_or(0.5),
        c2_x: c2_x.unwrap_or(0.5),
        c2_y: c2_y.unwrap_or(0.5),
    };
    ctrl.is_curved().then_some(ctrl)
}

/// Pass-2 post-processing over the parsed [`AlsSet`]:
/// 1. Extracts global `tempo_envelope` and `time_sig_envelope` from `master_track` using the
///    resolved `pointee_table`.
/// 2. Applies `<SendsPre>` pre/post-fader flags onto every track's `sends`.
/// 3. Sorts `locators` chronologically by beat time.
pub(crate) fn resolve_post_pass(set: &mut AlsSet) {
    for env in &set.master_track.automation_envelopes {
        let Some(target) = set.pointee_table.get(&env.pointee_id) else {
            continue;
        };
        match target.kind {
            AlsPointeeKind::Tempo => {
                set.tempo_envelope = env
                    .events
                    .iter()
                    .filter_map(|e| match e {
                        AlsAutomationEvent::Float(fe) => Some(*fe),
                        _ => None,
                    })
                    .collect();
            }
            AlsPointeeKind::TimeSignature => {
                set.time_sig_envelope = env
                    .events
                    .iter()
                    .filter_map(|e| match e {
                        AlsAutomationEvent::Enum(ee) => Some(*ee),
                        _ => None,
                    })
                    .collect();
            }
            _ => {}
        }
    }

    if !set.sends_pre.is_empty() {
        for track in &mut set.tracks {
            for send in &mut track.sends {
                if let Some(&pre) = set.sends_pre.get(send.index) {
                    send.pre_fader = pre;
                }
            }
        }
    }

    set.locators.sort_by(|a, b| a.time.total_cmp(&b.time));
}
