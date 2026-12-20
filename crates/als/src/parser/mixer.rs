//! Streaming parser for track and Master/Main `<Mixer>` blocks, sends, tempo, time signature,
//! and global groove amount.
//!
//! Owns [`MasterGlobals`] and [`parse_track_mixer`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{
    AlsMixerParam, AlsPanMode, AlsPointeeKind, AlsScaleInfo, AlsSend, AlsTimeSignature, AlsTrack,
};
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream};
use crate::schema::decode_packed_time_signature;

/// Global song fields stored inside `<MasterTrack>` / `<MainTrack>`'s `<Mixer>`.
#[derive(Debug, Default)]
pub(crate) struct MasterGlobals {
    pub(crate) tempo_manual: Option<f64>,
    pub(crate) tempo_effective: Option<f64>,
    pub(crate) time_signature: Option<AlsTimeSignature>,
    pub(crate) global_groove_amount: Option<f64>,
    pub(crate) scale_fallback: Option<AlsScaleInfo>,
}

/// Parses an already-opened track or master `<Mixer>` element.
pub(crate) fn parse_track_mixer<R: BufRead>(
    stream: &mut XmlStream<R>,
    track: &mut AlsTrack,
    ctx: &mut ParseContext,
    mut master_globals: Option<&mut MasterGlobals>,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "Volume" => {
                            if let Some(v) = parse_mixer_float_param(
                                stream,
                                AlsPointeeKind::TrackMixer {
                                    param: AlsMixerParam::Volume,
                                },
                                ctx,
                            )? {
                                track.volume = v;
                            }
                        }
                        "Pan" => {
                            if let Some(v) = parse_mixer_float_param(
                                stream,
                                AlsPointeeKind::TrackMixer {
                                    param: AlsMixerParam::Pan,
                                },
                                ctx,
                            )? {
                                track.pan = v;
                            }
                        }
                        "SplitStereoPanL" => {
                            if let Some(v) = parse_mixer_float_param(
                                stream,
                                AlsPointeeKind::TrackMixer {
                                    param: AlsMixerParam::SplitPanL,
                                },
                                ctx,
                            )? {
                                track.split_pan_l = v;
                            }
                        }
                        "SplitStereoPanR" => {
                            if let Some(v) = parse_mixer_float_param(
                                stream,
                                AlsPointeeKind::TrackMixer {
                                    param: AlsMixerParam::SplitPanR,
                                },
                                ctx,
                            )? {
                                track.split_pan_r = v;
                            }
                        }
                        "Speaker" => {
                            if let Some(v) = parse_mixer_bool_param(
                                stream,
                                AlsPointeeKind::TrackMixer {
                                    param: AlsMixerParam::Speaker,
                                },
                                ctx,
                            )? {
                                track.speaker = v;
                            }
                        }
                        "CrossFadeState" => {
                            let _ = parse_mixer_float_param(
                                stream,
                                AlsPointeeKind::TrackMixer {
                                    param: AlsMixerParam::CrossFadeState,
                                },
                                ctx,
                            )?;
                        }
                        "Sends" => {
                            parse_track_sends(stream, &mut track.sends, ctx)?;
                        }
                        "Tempo" if ctx.in_master => {
                            let (manual, effective) = parse_master_tempo(stream, ctx)?;
                            if let Some(mg) = master_globals.as_deref_mut() {
                                if manual.is_some() {
                                    mg.tempo_manual = manual;
                                }
                                if effective.is_some() {
                                    mg.tempo_effective = effective;
                                }
                            }
                        }
                        "TimeSignature" if ctx.in_master => {
                            let ts = parse_master_time_signature(stream, ctx)?;
                            if let Some(mg) = master_globals.as_deref_mut()
                                && ts.is_some()
                            {
                                mg.time_signature = ts;
                            }
                        }
                        "GlobalGrooveAmount" if ctx.in_master => {
                            let v = parse_mixer_float_param(
                                stream,
                                AlsPointeeKind::GlobalGrooveAmount,
                                ctx,
                            )?;
                            if let Some(mg) = master_globals.as_deref_mut()
                                && v.is_some()
                            {
                                mg.global_groove_amount = v;
                            }
                        }
                        "PanMode" => {
                            if attrs.value_i32() == Some(1) {
                                track.pan_mode = AlsPanMode::SplitStereo;
                            }
                            depth += 1;
                        }
                        "SoloSink" => {
                            if let Some(v) = attrs.value_bool() {
                                track.solo = v;
                            }
                            depth += 1;
                        }
                        _ => depth += 1,
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "PanMode" if attrs.value_i32() == Some(1) => {
                            track.pan_mode = AlsPanMode::SplitStereo;
                        }
                        "SoloSink" => {
                            if let Some(v) = attrs.value_bool() {
                                track.solo = v;
                            }
                        }
                        _ => {}
                    }
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Mixer>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_mixer_float_param<R: BufRead>(
    stream: &mut XmlStream<R>,
    kind: AlsPointeeKind,
    ctx: &mut ParseContext,
) -> Result<Option<f64>, AlsError> {
    let mut value = None;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    handle_mixer_float_child(&name, &attrs, &kind, &mut value, ctx);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    handle_mixer_float_child(&name, &attrs, &kind, &mut value, ctx);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside mixer parameter".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(value)
}

fn handle_mixer_float_child(
    tag: &str,
    attrs: &[(String, String)],
    kind: &AlsPointeeKind,
    value: &mut Option<f64>,
    ctx: &mut ParseContext,
) {
    match tag {
        "Manual" => {
            if let Some(v) = attrs.value_f64() {
                *value = Some(v);
            }
        }
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(pid, tag == "ModulationTarget", kind.clone());
            }
        }
        _ => {}
    }
}

fn parse_mixer_bool_param<R: BufRead>(
    stream: &mut XmlStream<R>,
    kind: AlsPointeeKind,
    ctx: &mut ParseContext,
) -> Result<Option<bool>, AlsError> {
    let mut value = None;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    handle_mixer_bool_child(&name, &attrs, &kind, &mut value, ctx);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    handle_mixer_bool_child(&name, &attrs, &kind, &mut value, ctx);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside mixer bool parameter".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(value)
}

fn handle_mixer_bool_child(
    tag: &str,
    attrs: &[(String, String)],
    kind: &AlsPointeeKind,
    value: &mut Option<bool>,
    ctx: &mut ParseContext,
) {
    match tag {
        "Manual" => {
            if let Some(v) = attrs.value_bool() {
                *value = Some(v);
            }
        }
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(pid, tag == "ModulationTarget", kind.clone());
            }
        }
        _ => {}
    }
}

fn parse_master_tempo<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &mut ParseContext,
) -> Result<(Option<f64>, Option<f64>), AlsError> {
    let mut manual = None;
    let mut effective = None;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    handle_tempo_child(&name, &attrs, &mut manual, &mut effective, ctx);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    handle_tempo_child(&name, &attrs, &mut manual, &mut effective, ctx);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside master <Tempo>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok((manual, effective))
}

fn handle_tempo_child(
    tag: &str,
    attrs: &[(String, String)],
    manual: &mut Option<f64>,
    effective: &mut Option<f64>,
    ctx: &mut ParseContext,
) {
    match tag {
        "Manual" => *manual = attrs.value_f64(),
        "Effective" => *effective = attrs.value_f64(),
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(pid, tag == "ModulationTarget", AlsPointeeKind::Tempo);
            }
        }
        _ => {}
    }
}

fn parse_master_time_signature<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &mut ParseContext,
) -> Result<Option<AlsTimeSignature>, AlsError> {
    let mut numer = None;
    let mut denom = None;
    let mut encoded = None;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    handle_ts_child(&name, &attrs, &mut numer, &mut denom, &mut encoded, ctx);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    handle_ts_child(&name, &attrs, &mut numer, &mut denom, &mut encoded, ctx);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside master <TimeSignature>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    let ts = match (numer, denom) {
        (Some(numerator), Some(denominator)) => Some(AlsTimeSignature {
            numerator,
            denominator,
        }),
        _ => encoded
            .and_then(decode_packed_time_signature)
            .map(|(numerator, denominator)| AlsTimeSignature {
                numerator,
                denominator,
            }),
    };
    Ok(ts)
}

fn handle_ts_child(
    tag: &str,
    attrs: &[(String, String)],
    numer: &mut Option<u32>,
    denom: &mut Option<u32>,
    encoded: &mut Option<i64>,
    ctx: &mut ParseContext,
) {
    match tag {
        "Numerator" => *numer = attrs.value_u32(),
        "Denominator" => *denom = attrs.value_u32(),
        "Manual" => *encoded = attrs.value_i64(),
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    pid,
                    tag == "ModulationTarget",
                    AlsPointeeKind::TimeSignature,
                );
            }
        }
        _ => {}
    }
}

fn parse_track_sends<R: BufRead>(
    stream: &mut XmlStream<R>,
    sends_out: &mut Vec<AlsSend>,
    ctx: &mut ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    let mut in_holder = false;
    let mut current_index: usize = 0;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 && name == "TrackSendHolder" {
                    current_index = sends_out.len();
                    sends_out.push(AlsSend {
                        index: current_index,
                        level: 0.000_316_227_757_1,
                        pre_fader: false,
                    });
                    in_holder = true;
                    depth += 1;
                } else if depth == 2 && in_holder && name == "Send" {
                    if let Some(v) = parse_mixer_float_param(
                        stream,
                        AlsPointeeKind::TrackSend {
                            send_index: current_index,
                        },
                        ctx,
                    )? && let Some(slot) = sends_out.get_mut(current_index)
                    {
                        slot.level = v;
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "TrackSendHolder" {
                    in_holder = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Sends>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}
