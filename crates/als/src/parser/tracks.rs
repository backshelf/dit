//! Streaming parser for Ableton tracks (`AudioTrack`, `MidiTrack`, `GroupTrack`, `ReturnTrack`,
//! `MasterTrack`/`MainTrack`), track metadata, automation envelopes, and comping take lanes.
//!
//! Owns [`parse_track`]; delegates `<Mixer>` to [`crate::parser::mixer`] and
//! `<MainSequencer>`/`<FreezeSequencer>` to [`crate::parser::sequencer`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsDroppedSessionClip, AlsTakeLane, AlsTrack, AlsTrackDelay, AlsTrackKind};
use crate::parser::automation::parse_envelope;
use crate::parser::clips::parse_audio_clip;
use crate::parser::devices::parse_device_chain;
use crate::parser::midi_clip::parse_midi_clip;
use crate::parser::mixer::{MasterGlobals, parse_track_mixer};
use crate::parser::sequencer::{parse_freeze_sequencer, parse_main_sequencer};
use crate::parser::stream::{
    AttrsExt, ParseContext, StreamEvent, XmlStream, parse_routing, parse_scale_info,
};
use crate::schema::normalize_color_index;

/// Parses an already-opened track element (`AudioTrack`, `MidiTrack`, `GroupTrack`, `ReturnTrack`,
/// `MasterTrack`, or `MainTrack`).
pub(crate) fn parse_track<R: BufRead>(
    stream: &mut XmlStream<R>,
    kind: AlsTrackKind,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &mut ParseContext,
    dropped_session: &mut Vec<AlsDroppedSessionClip>,
    mut master_globals: Option<&mut MasterGlobals>,
) -> Result<AlsTrack, AlsError> {
    let id = open_attrs.attr_i64("Id").unwrap_or(-1);
    let mut track = AlsTrack::new(id, kind);
    if kind == AlsTrackKind::Master {
        track.name = "Master".to_string();
    }
    if is_empty {
        return Ok(track);
    }

    let prev_track_id = ctx.current_track_id;
    let prev_track_name = std::mem::take(&mut ctx.current_track_name);
    let prev_master = ctx.in_master;
    ctx.current_track_id = (id >= 0).then_some(id);
    ctx.in_master = kind == AlsTrackKind::Master;

    let mut depth: usize = 1;
    let res: Result<(), AlsError> = (|| {
        while depth > 0 {
            match stream.next_event()? {
                StreamEvent::Start { name, attrs } => {
                    if depth == 1 {
                        match name.as_str() {
                            "Name" => {
                                let (eff, usr) = parse_track_name(stream)?;
                                track.user_name = usr;
                                if !eff.is_empty() {
                                    track.name = eff;
                                } else if !track.user_name.is_empty() {
                                    track.name = track.user_name.clone();
                                }
                                ctx.current_track_name = track.name.clone();
                            }
                            "TrackDelay" => {
                                track.track_delay = parse_track_delay(stream)?;
                                if !track.track_delay.is_sample_based {
                                    track.track_delay_ms = track.track_delay.value;
                                }
                            }
                            "AutomationEnvelopes" => {
                                parse_track_automation_envelopes(
                                    stream,
                                    &mut track.automation_envelopes,
                                )?;
                            }
                            "TakeLanes" => {
                                let (lanes, folded) = parse_take_lanes(stream, ctx)?;
                                track.take_lanes = lanes;
                                track.take_lanes_folded = folded;
                            }
                            "DeviceChain" => {
                                parse_track_device_chain(
                                    stream,
                                    &mut track,
                                    ctx,
                                    dropped_session,
                                    master_globals.as_deref_mut(),
                                )?;
                            }
                            "ScaleInformation" => {
                                let parsed = parse_scale_info(stream, false)?;
                                if let Some(mg) = master_globals.as_deref_mut()
                                    && mg.scale_fallback.is_none()
                                {
                                    mg.scale_fallback = parsed;
                                }
                            }
                            "ViewData" | "SavedPlayingSlot" | "SavedPlayingOffset" => {
                                stream.skip_element()?;
                            }
                            _ => {
                                apply_track_scalar(&name, &attrs, ctx.live_major, &mut track);
                                depth += 1;
                            }
                        }
                    } else {
                        depth += 1;
                    }
                }
                StreamEvent::Empty { name, attrs } => {
                    if depth == 1 {
                        apply_track_scalar(&name, &attrs, ctx.live_major, &mut track);
                    }
                }
                StreamEvent::End { .. } => depth -= 1,
                StreamEvent::Eof => {
                    return Err(AlsError::Malformed(
                        "unexpected EOF inside track element".to_string(),
                    ));
                }
                StreamEvent::Text(_) => {}
            }
        }
        Ok(())
    })();

    ctx.current_track_id = prev_track_id;
    ctx.current_track_name = prev_track_name;
    ctx.in_master = prev_master;

    res?;
    Ok(track)
}

fn apply_track_scalar(
    tag: &str,
    attrs: &[(String, String)],
    live_major: Option<u32>,
    track: &mut AlsTrack,
) {
    match tag {
        "Color" | "ColorIndex" => {
            if let Some(raw) = attrs.value_i64()
                && let Some(idx) = normalize_color_index(tag, raw, live_major)
            {
                track.color_index = Some(idx);
            }
        }
        "TrackGroupId" => {
            if let Some(gid) = attrs.value_i64()
                && gid >= 0
            {
                track.track_group_id = Some(gid);
            }
        }
        "TrackUnfolded" => {
            if let Some(v) = attrs.value_bool() {
                track.unfolded = v;
            }
        }
        "Freeze" => {
            if let Some(v) = attrs.value_bool() {
                track.frozen = v;
            }
        }
        _ => {}
    }
}

fn parse_track_name<R: BufRead>(stream: &mut XmlStream<R>) -> Result<(String, String), AlsError> {
    let mut effective = String::new();
    let mut user = String::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "EffectiveName" => {
                            if let Some(v) = attrs.value() {
                                effective = v.to_string();
                            }
                        }
                        "UserName" => {
                            if let Some(v) = attrs.value() {
                                user = v.to_string();
                            }
                        }
                        _ => {}
                    }
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "EffectiveName" => {
                            if let Some(v) = attrs.value() {
                                effective = v.to_string();
                            }
                        }
                        "UserName" => {
                            if let Some(v) = attrs.value() {
                                user = v.to_string();
                            }
                        }
                        _ => {}
                    }
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside track <Name>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok((effective, user))
}

fn parse_track_delay<R: BufRead>(stream: &mut XmlStream<R>) -> Result<AlsTrackDelay, AlsError> {
    let mut delay = AlsTrackDelay::default();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_track_delay_field(&name, &attrs, &mut delay);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_track_delay_field(&name, &attrs, &mut delay);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <TrackDelay>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(delay)
}

fn apply_track_delay_field(tag: &str, attrs: &[(String, String)], delay: &mut AlsTrackDelay) {
    match tag {
        "Value" => {
            if let Some(v) = attrs.value_f64() {
                delay.value = v;
            }
        }
        "IsValueSampleBased" => {
            if let Some(v) = attrs.value_bool() {
                delay.is_sample_based = v;
            }
        }
        _ => {}
    }
}

fn parse_track_automation_envelopes<R: BufRead>(
    stream: &mut XmlStream<R>,
    out: &mut Vec<crate::ir::AlsAutomationEnvelope>,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "AutomationEnvelope" {
                    out.push(parse_envelope(stream, &attrs, false)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "AutomationEnvelope" {
                    out.push(parse_envelope(stream, &attrs, true)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <AutomationEnvelopes>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_take_lanes<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &ParseContext,
) -> Result<(Vec<AlsTakeLane>, bool), AlsError> {
    let mut lanes = Vec::new();
    let mut folded = true;
    let mut depth: usize = 1;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "AreTakeLanesFolded" {
                    if let Some(v) = attrs.value_bool() {
                        folded = v;
                    }
                    depth += 1;
                } else if name == "TakeLane" {
                    lanes.push(parse_single_take_lane(stream, &attrs, ctx)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && name == "AreTakeLanesFolded"
                    && let Some(v) = attrs.value_bool()
                {
                    folded = v;
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <TakeLanes>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok((lanes, folded))
}

fn parse_single_take_lane<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    ctx: &ParseContext,
) -> Result<AlsTakeLane, AlsError> {
    let mut lane = AlsTakeLane {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        ..AlsTakeLane::default()
    };
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "Name" {
                    if let Some(v) = attrs.value() {
                        lane.name = v.to_string();
                    }
                    depth += 1;
                } else if name == "AudioClip" && attrs.attr("Id").is_some() {
                    lane.audio_clips
                        .push(parse_audio_clip(stream, &attrs, false, ctx)?);
                } else if name == "MidiClip" && attrs.attr("Id").is_some() {
                    lane.midi_clips
                        .push(parse_midi_clip(stream, &attrs, false, ctx)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && name == "Name"
                    && let Some(v) = attrs.value()
                {
                    lane.name = v.to_string();
                } else if name == "AudioClip" && attrs.attr("Id").is_some() {
                    lane.audio_clips
                        .push(parse_audio_clip(stream, &attrs, true, ctx)?);
                } else if name == "MidiClip" && attrs.attr("Id").is_some() {
                    lane.midi_clips
                        .push(parse_midi_clip(stream, &attrs, true, ctx)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <TakeLane>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(lane)
}

fn parse_track_device_chain<R: BufRead>(
    stream: &mut XmlStream<R>,
    track: &mut AlsTrack,
    ctx: &mut ParseContext,
    dropped_session: &mut Vec<AlsDroppedSessionClip>,
    mut master_globals: Option<&mut MasterGlobals>,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 {
                    match name.as_str() {
                        "AudioInputRouting" => {
                            track.audio_in = Some(parse_routing(stream, false)?);
                        }
                        "AudioOutputRouting" => {
                            track.audio_out = Some(parse_routing(stream, false)?);
                        }
                        "MidiInputRouting" => {
                            track.midi_in = Some(parse_routing(stream, false)?);
                        }
                        "MidiOutputRouting" => {
                            track.midi_out = Some(parse_routing(stream, false)?);
                        }
                        "Mixer" => {
                            parse_track_mixer(stream, track, ctx, master_globals.as_deref_mut())?;
                        }
                        "MainSequencer" => {
                            parse_main_sequencer(stream, track, ctx, dropped_session)?;
                        }
                        "FreezeSequencer" => {
                            parse_freeze_sequencer(stream, &mut track.freeze_clips, ctx)?;
                        }
                        "Devices" => {
                            track.device_chain = parse_device_chain(stream, false, ctx)?;
                        }
                        "DeviceChain" => {
                            parse_inner_device_chain(stream, &mut track.device_chain, ctx)?;
                        }
                        "AutomationLanes" | "ClipEnvelopeChooserViewState" => {
                            stream.skip_element()?;
                        }
                        _ => depth += 1,
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside track <DeviceChain>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_inner_device_chain<R: BufRead>(
    stream: &mut XmlStream<R>,
    devices_out: &mut Vec<crate::ir::AlsDevice>,
    ctx: &mut ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 && name == "Devices" {
                    *devices_out = parse_device_chain(stream, false, ctx)?;
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside inner <DeviceChain>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}
