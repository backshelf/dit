//! Streaming Ableton Live Set (`.als`) parser orchestration.
//!
//! Owns [`parse_reader`], wiring top-level `<Ableton>` / `<LiveSet>` sections (`Tracks`,
//! `MainTrack`/`MasterTrack`, `SendsPre`, `Transport`, `Locators`, `GroovePool`,
//! `ScaleInformation`, `InKey`) to the specialized sub-parsers and running Pass-2 `PointeeId`
//! resolution.

pub(crate) mod automation;
pub(crate) mod clips;
pub(crate) mod devices;
pub mod media;
pub(crate) mod midi_clip;
pub(crate) mod mixer;
pub(crate) mod native_device;
pub(crate) mod plugins;
pub(crate) mod rack_chains;
pub(crate) mod racks;
pub(crate) mod sequencer;
pub(crate) mod stream;
pub(crate) mod tracks;

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsGroove, AlsLocator, AlsLoopRegion, AlsSet, AlsTrackKind};
use crate::parser::automation::resolve_post_pass;
use crate::parser::midi_clip::parse_midi_clip;
use crate::parser::mixer::MasterGlobals;
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream, parse_scale_info};
use crate::parser::tracks::parse_track;
use crate::schema::parse_live_major;

/// Streams an uncompressed `.als` XML document from `reader` into a fully resolved [`AlsSet`].
pub fn parse_reader<R: BufRead>(reader: R) -> Result<AlsSet, AlsError> {
    let mut stream = XmlStream::new(reader);
    let mut set = AlsSet::default();
    let mut ctx = ParseContext::default();
    let mut master_globals = MasterGlobals::default();
    let mut seen_root = false;

    loop {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                seen_root = true;
                if name == "Ableton" {
                    apply_root_attrs(&attrs, &mut set, &mut ctx);
                    parse_ableton_root(&mut stream, &mut set, &mut ctx, &mut master_globals)?;
                } else {
                    stream.skip_element()?;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                seen_root = true;
                if name == "Ableton" {
                    apply_root_attrs(&attrs, &mut set, &mut ctx);
                }
            }
            StreamEvent::Eof => break,
            StreamEvent::End { .. } => {
                return Err(AlsError::Malformed(
                    "unexpected closing tag at root".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    if !seen_root {
        return Err(AlsError::Malformed("no root element".to_string()));
    }

    if let Some(tempo) = master_globals
        .tempo_manual
        .or(master_globals.tempo_effective)
    {
        set.tempo_manual = tempo;
    }
    if master_globals.time_signature.is_some() {
        set.time_signature_manual = master_globals.time_signature;
    }
    if let Some(groove_amt) = master_globals.global_groove_amount {
        set.global_groove_amount = groove_amt;
    }
    if set.global_scale.is_none() {
        set.global_scale = master_globals.scale_fallback;
    }

    set.pointee_table = ctx.pointee_table;
    resolve_post_pass(&mut set);
    Ok(set)
}

fn apply_root_attrs(attrs: &[(String, String)], set: &mut AlsSet, ctx: &mut ParseContext) {
    if let Some(c) = attrs.attr("Creator") {
        set.creator = c.to_string();
    }
    if let Some(maj) = attrs.attr_u32("MajorVersion") {
        set.major_version = maj;
    }
    if let Some(min) = attrs.attr("MinorVersion") {
        set.minor_version = min.to_string();
    }
    let live_major = parse_live_major(
        (!set.creator.is_empty()).then_some(set.creator.as_str()),
        (!set.minor_version.is_empty()).then_some(set.minor_version.as_str()),
    );
    set.live_major = live_major;
    ctx.live_major = live_major;
}

fn parse_ableton_root<R: BufRead>(
    stream: &mut XmlStream<R>,
    set: &mut AlsSet,
    ctx: &mut ParseContext,
    master_globals: &mut MasterGlobals,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 && name == "LiveSet" {
                    parse_live_set(stream, set, ctx, master_globals)?;
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Ableton>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_live_set<R: BufRead>(
    stream: &mut XmlStream<R>,
    set: &mut AlsSet,
    ctx: &mut ParseContext,
    master_globals: &mut MasterGlobals,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "Tracks" => parse_tracks_container(stream, set, ctx)?,
                        "MainTrack" | "MasterTrack" => {
                            set.master_track = parse_track(
                                stream,
                                AlsTrackKind::Master,
                                &attrs,
                                false,
                                ctx,
                                &mut set.dropped_session_clips,
                                Some(master_globals),
                            )?;
                        }
                        "SendsPre" => set.sends_pre = parse_sends_pre(stream)?,
                        "Transport" => set.arrangement_loop = parse_transport(stream)?,
                        "Locators" => set.locators = parse_locators(stream)?,
                        "GroovePool" => set.groove_pool = parse_groove_pool(stream, ctx)?,
                        "ScaleInformation" => {
                            set.global_scale = parse_scale_info(stream, false)?;
                        }
                        "InKey" => {
                            if let Some(v) = attrs.value_bool() {
                                set.in_key = v;
                            }
                            depth += 1;
                        }
                        "PreHearTrack"
                        | "Scenes"
                        | "SceneNames"
                        | "ViewStates"
                        | "ViewData"
                        | "PushData"
                        | "NoteAlgorithms"
                        | "TracksListWrapper"
                        | "VisibleTracksListWrapper"
                        | "ReturnTracksListWrapper"
                        | "ScenesListWrapper"
                        | "CuePointsListWrapper" => stream.skip_element()?,
                        _ => depth += 1,
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && name == "InKey"
                    && let Some(v) = attrs.value_bool()
                {
                    set.in_key = v;
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <LiveSet>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_tracks_container<R: BufRead>(
    stream: &mut XmlStream<R>,
    set: &mut AlsSet,
    ctx: &mut ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1
                    && let Some(kind) = track_kind_for_tag(&name)
                {
                    let track = parse_track(
                        stream,
                        kind,
                        &attrs,
                        false,
                        ctx,
                        &mut set.dropped_session_clips,
                        None,
                    )?;
                    set.tracks.push(track);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && let Some(kind) = track_kind_for_tag(&name)
                {
                    let track = parse_track(
                        stream,
                        kind,
                        &attrs,
                        true,
                        ctx,
                        &mut set.dropped_session_clips,
                        None,
                    )?;
                    set.tracks.push(track);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Tracks>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn track_kind_for_tag(tag: &str) -> Option<AlsTrackKind> {
    match tag {
        "AudioTrack" => Some(AlsTrackKind::Audio),
        "MidiTrack" => Some(AlsTrackKind::Midi),
        "GroupTrack" => Some(AlsTrackKind::Group),
        "ReturnTrack" => Some(AlsTrackKind::Return),
        _ => None,
    }
}

fn parse_sends_pre<R: BufRead>(stream: &mut XmlStream<R>) -> Result<Vec<bool>, AlsError> {
    let mut out = Vec::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "SendPreBool" {
                    out.push(attrs.value_bool().unwrap_or(false));
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 && name == "SendPreBool" {
                    out.push(attrs.value_bool().unwrap_or(false));
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <SendsPre>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(out)
}

fn parse_transport<R: BufRead>(stream: &mut XmlStream<R>) -> Result<AlsLoopRegion, AlsError> {
    let mut loop_region = AlsLoopRegion::default();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_transport_field(&name, &attrs, &mut loop_region);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_transport_field(&name, &attrs, &mut loop_region);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Transport>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(loop_region)
}

fn apply_transport_field(tag: &str, attrs: &[(String, String)], lp: &mut AlsLoopRegion) {
    match tag {
        "LoopOn" => {
            if let Some(v) = attrs.value_bool() {
                lp.on = v;
            }
        }
        "LoopStart" => {
            if let Some(v) = attrs.value_f64() {
                lp.start = v;
            }
        }
        "LoopLength" => {
            if let Some(v) = attrs.value_f64() {
                lp.length = v;
            }
        }
        _ => {}
    }
}

fn parse_locators<R: BufRead>(stream: &mut XmlStream<R>) -> Result<Vec<AlsLocator>, AlsError> {
    let mut out = Vec::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "Locator" {
                    out.push(parse_single_locator(stream, &attrs)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Locators>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(out)
}

fn parse_single_locator<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
) -> Result<AlsLocator, AlsError> {
    let mut loc = AlsLocator {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        time: 0.0,
        name: String::new(),
        annotation: String::new(),
    };
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_locator_field(&name, &attrs, &mut loc);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_locator_field(&name, &attrs, &mut loc);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Locator>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(loc)
}

fn apply_locator_field(tag: &str, attrs: &[(String, String)], loc: &mut AlsLocator) {
    match tag {
        "Time" => {
            if let Some(v) = attrs.value_f64() {
                loc.time = v;
            }
        }
        "Name" => {
            if let Some(v) = attrs.value() {
                loc.name = v.to_string();
            }
        }
        "Annotation" => {
            if let Some(v) = attrs.value() {
                loc.annotation = v.to_string();
            }
        }
        _ => {}
    }
}

fn parse_groove_pool<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &ParseContext,
) -> Result<Vec<AlsGroove>, AlsError> {
    let mut out = Vec::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "Groove" {
                    out.push(parse_single_groove(stream, &attrs, ctx)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <GroovePool>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(out)
}

fn parse_single_groove<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    ctx: &ParseContext,
) -> Result<AlsGroove, AlsError> {
    let mut groove = AlsGroove {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        name: String::new(),
        grid: 3,
        quantization_amount: 0.0,
        timing_amount: 100.0,
        random_amount: 0.0,
        velocity_amount: 0.0,
        clip: None,
    };
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "SourceContext" {
                    stream.skip_element()?;
                } else if name == "MidiClip" {
                    groove.clip = Some(parse_midi_clip(stream, &attrs, false, ctx)?);
                } else {
                    if depth == 1 {
                        apply_groove_field(&name, &attrs, &mut groove);
                    }
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_groove_field(&name, &attrs, &mut groove);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Groove>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(groove)
}

fn apply_groove_field(tag: &str, attrs: &[(String, String)], groove: &mut AlsGroove) {
    match tag {
        "Name" => {
            if let Some(v) = attrs.value() {
                groove.name = v.to_string();
            }
        }
        "Grid" => {
            if let Some(v) = attrs.value_i32() {
                groove.grid = v;
            }
        }
        "QuantizationAmount" => {
            if let Some(v) = attrs.value_f64() {
                groove.quantization_amount = v;
            }
        }
        "TimingAmount" => {
            if let Some(v) = attrs.value_f64() {
                groove.timing_amount = v;
            }
        }
        "RandomAmount" => {
            if let Some(v) = attrs.value_f64() {
                groove.random_amount = v;
            }
        }
        "VelocityAmount" => {
            if let Some(v) = attrs.value_f64() {
                groove.velocity_amount = v;
            }
        }
        _ => {}
    }
}
