//! Streaming parser for `<AudioClip>` elements, clip loops, fades, warp markers, grooves, and
//! Session clip summaries.
//!
//! Owns [`parse_audio_clip`], [`parse_session_clip_name`], and shared clip helpers reused by
//! [`crate::parser::midi_clip`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{
    AlsAudioClip, AlsAutomationEnvelope, AlsClipFades, AlsClipLoop, AlsWarpMarker, AlsWarpMode,
};
use crate::parser::automation::parse_envelope;
use crate::parser::media::parse_sample_ref;
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream};
use crate::schema::normalize_color_index;

/// Parses an already-opened `<AudioClip>` element.
pub(crate) fn parse_audio_clip<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &ParseContext,
) -> Result<AlsAudioClip, AlsError> {
    let mut clip = AlsAudioClip {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        time: open_attrs.attr_f64("Time").unwrap_or(0.0),
        ..AlsAudioClip::default()
    };
    if is_empty {
        return Ok(clip);
    }

    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "Loop" => clip.loop_region = parse_clip_loop(stream, false)?,
                        "Fades" => clip.fades = parse_clip_fades(stream, false)?,
                        "WarpMarkers" => clip.warp_markers = parse_warp_markers(stream, false)?,
                        "SampleRef" => clip.file_ref = parse_sample_ref(stream, false)?,
                        "Envelopes" => {
                            clip.clip_envelopes = parse_clip_envelopes(stream, false)?;
                        }
                        "GrooveSettings" => {
                            clip.groove_id = parse_groove_settings(stream, false)?;
                        }
                        "Onsets"
                        | "SavedWarpMarkersForStretched"
                        | "TimeSignature"
                        | "ScrollerTimePreserver"
                        | "TimeSelection"
                        | "FollowAction"
                        | "Grid"
                        | "ScaleInformation" => stream.skip_element()?,
                        _ => {
                            apply_audio_clip_scalar(&name, &attrs, ctx.live_major, &mut clip);
                            depth += 1;
                        }
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_audio_clip_scalar(&name, &attrs, ctx.live_major, &mut clip);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <AudioClip>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(clip)
}

fn apply_audio_clip_scalar(
    tag: &str,
    attrs: &[(String, String)],
    live_major: Option<u32>,
    clip: &mut AlsAudioClip,
) {
    match tag {
        "Name" => {
            if let Some(v) = attrs.value() {
                clip.name = v.to_string();
            }
        }
        "CurrentStart" => {
            if let Some(v) = attrs.value_f64() {
                clip.current_start = v;
            }
        }
        "CurrentEnd" => {
            if let Some(v) = attrs.value_f64() {
                clip.current_end = v;
            }
        }
        "Disabled" => {
            if let Some(v) = attrs.value_bool() {
                clip.disabled = v;
            }
        }
        "IsWarped" => {
            if let Some(v) = attrs.value_bool() {
                clip.is_warped = v;
            }
        }
        "WarpMode" => {
            if let Some(v) = attrs.value_i32() {
                clip.warp_mode = AlsWarpMode::from_raw(v);
            }
        }
        "TransientResolution" => {
            if let Some(v) = attrs.value_i32() {
                clip.beats_params.transient_resolution = v;
            }
        }
        "TransientLoopMode" => {
            if let Some(v) = attrs.value_i32() {
                clip.beats_params.transient_loop_mode = v;
            }
        }
        "TransientEnvelope" => {
            if let Some(v) = attrs.value_f64() {
                clip.beats_params.transient_envelope = v;
            }
        }
        "ComplexProFormants" => {
            if let Some(v) = attrs.value_f64() {
                clip.complex_pro_params.formants = v;
            }
        }
        "ComplexProEnvelope" => {
            if let Some(v) = attrs.value_f64() {
                clip.complex_pro_params.envelope = v;
            }
        }
        "GranularityTexture" => {
            if let Some(v) = attrs.value_f64() {
                clip.texture_params.grain_size = v;
            }
        }
        "FluctuationTexture" => {
            if let Some(v) = attrs.value_f64() {
                clip.texture_params.flux = v;
            }
        }
        "GranularityTones" => {
            if let Some(v) = attrs.value_f64() {
                clip.tones_params.grain_size = v;
            }
        }
        "PitchCoarse" => {
            if let Some(v) = attrs.value_f64() {
                clip.pitch_coarse = v;
            }
        }
        "PitchFine" => {
            if let Some(v) = attrs.value_f64() {
                clip.pitch_fine = v;
            }
        }
        "SampleVolume" => {
            if let Some(v) = attrs.value_f64() {
                clip.sample_volume = v;
            }
        }
        "Fade" => {
            if let Some(v) = attrs.value_bool() {
                clip.fade_enabled = v;
            }
        }
        "Color" | "ColorIndex" => {
            if let Some(raw) = attrs.value_i64()
                && let Some(idx) = normalize_color_index(tag, raw, live_major)
            {
                clip.color_index = Some(idx);
            }
        }
        "TakeId" => {
            if let Some(v) = attrs.value_i64()
                && v >= 0
            {
                clip.take_id = Some(v);
            }
        }
        _ => {}
    }
}

/// Lightweight reader for Session View clips that extracts only `<Name Value="..."/>` and skips
/// the remainder of the clip body.
pub(crate) fn parse_session_clip_name<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<String, AlsError> {
    if is_empty {
        return Ok(String::new());
    }
    let mut clip_name = String::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "Name" {
                    if let Some(v) = attrs.value() {
                        clip_name = v.to_string();
                    }
                    depth += 1;
                } else if depth == 1 {
                    stream.skip_element()?;
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && name == "Name"
                    && let Some(v) = attrs.value()
                {
                    clip_name = v.to_string();
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside Session clip".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(clip_name)
}

/// Parses a clip `<Loop>` element.
pub(crate) fn parse_clip_loop<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<AlsClipLoop, AlsError> {
    let mut lp = AlsClipLoop::default();
    if is_empty {
        return Ok(lp);
    }
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_loop_field(&name, &attrs, &mut lp);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_loop_field(&name, &attrs, &mut lp);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Loop>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(lp)
}

fn apply_loop_field(tag: &str, attrs: &[(String, String)], lp: &mut AlsClipLoop) {
    match tag {
        "LoopOn" => {
            if let Some(v) = attrs.value_bool() {
                lp.loop_on = v;
            }
        }
        "LoopStart" => {
            if let Some(v) = attrs.value_f64() {
                lp.loop_start = v;
            }
        }
        "LoopEnd" => {
            if let Some(v) = attrs.value_f64() {
                lp.loop_end = v;
            }
        }
        "StartRelative" => {
            if let Some(v) = attrs.value_f64() {
                lp.start_relative = v;
            }
        }
        "OutMarker" => {
            if let Some(v) = attrs.value_f64() {
                lp.out_marker = v;
            }
        }
        "HiddenLoopStart" => {
            if let Some(v) = attrs.value_f64() {
                lp.hidden_loop_start = v;
            }
        }
        "HiddenLoopEnd" => {
            if let Some(v) = attrs.value_f64() {
                lp.hidden_loop_end = v;
            }
        }
        _ => {}
    }
}

fn parse_clip_fades<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<AlsClipFades, AlsError> {
    let mut fades = AlsClipFades::default();
    if is_empty {
        return Ok(fades);
    }
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_fade_field(&name, &attrs, &mut fades);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_fade_field(&name, &attrs, &mut fades);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Fades>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(fades)
}

fn apply_fade_field(tag: &str, attrs: &[(String, String)], fades: &mut AlsClipFades) {
    match tag {
        "FadeInLength" => {
            if let Some(v) = attrs.value_f64() {
                fades.fade_in_len = v;
            }
        }
        "FadeOutLength" => {
            if let Some(v) = attrs.value_f64() {
                fades.fade_out_len = v;
            }
        }
        "FadeInCurveSkew" => {
            if let Some(v) = attrs.value_f64() {
                fades.fade_in_skew = v;
            }
        }
        "FadeInCurveSlope" => {
            if let Some(v) = attrs.value_f64() {
                fades.fade_in_slope = v;
            }
        }
        "FadeOutCurveSkew" => {
            if let Some(v) = attrs.value_f64() {
                fades.fade_out_skew = v;
            }
        }
        "FadeOutCurveSlope" => {
            if let Some(v) = attrs.value_f64() {
                fades.fade_out_slope = v;
            }
        }
        "CrossfadeInState" => {
            if let Some(v) = attrs.value_i32() {
                fades.crossfade_in_state = v;
            }
        }
        "IsDefaultFadeIn" => {
            if let Some(v) = attrs.value_bool() {
                fades.is_default_fade_in = v;
            }
        }
        "IsDefaultFadeOut" => {
            if let Some(v) = attrs.value_bool() {
                fades.is_default_fade_out = v;
            }
        }
        _ => {}
    }
}

fn parse_warp_markers<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<Vec<AlsWarpMarker>, AlsError> {
    let mut markers = Vec::new();
    if is_empty {
        return Ok(markers);
    }
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "WarpMarker" {
                    push_warp_marker(&attrs, &mut markers);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 && name == "WarpMarker" {
                    push_warp_marker(&attrs, &mut markers);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <WarpMarkers>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(markers)
}

fn push_warp_marker(attrs: &[(String, String)], markers: &mut Vec<AlsWarpMarker>) {
    if let (Some(sec_time), Some(beat_time)) =
        (attrs.attr_f64("SecTime"), attrs.attr_f64("BeatTime"))
    {
        markers.push(AlsWarpMarker {
            sec_time,
            beat_time,
        });
    }
}

/// Parses a clip `<GrooveSettings>` block, returning `None` when `GrooveId == -1`.
pub(crate) fn parse_groove_settings<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<Option<i64>, AlsError> {
    if is_empty {
        return Ok(None);
    }
    let mut groove_id = None;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1
                    && name == "GrooveId"
                    && let Some(id) = attrs.value_i64()
                    && id >= 0
                {
                    groove_id = Some(id);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && name == "GrooveId"
                    && let Some(id) = attrs.value_i64()
                    && id >= 0
                {
                    groove_id = Some(id);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <GrooveSettings>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(groove_id)
}

/// Parses a clip `<Envelopes>` container collecting all `<ClipEnvelope>` children.
pub(crate) fn parse_clip_envelopes<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<Vec<AlsAutomationEnvelope>, AlsError> {
    let mut envelopes = Vec::new();
    if is_empty {
        return Ok(envelopes);
    }
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "ClipEnvelope" {
                    envelopes.push(parse_envelope(stream, &attrs, false)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "ClipEnvelope" {
                    envelopes.push(parse_envelope(stream, &attrs, true)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside clip <Envelopes>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(envelopes)
}
