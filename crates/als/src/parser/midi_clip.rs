//! Streaming parser for `<MidiClip>` elements, buffered `<KeyTrack>` notes, and MPE
//! `<PerNoteEventStore>` expression lists.
//!
//! Owns [`parse_midi_clip`], sharing loop/groove/envelope helpers with [`crate::parser::clips`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsMidiClip, AlsMidiNote, AlsPerNoteEvent, AlsPerNoteEventList};
use crate::parser::clips::{parse_clip_envelopes, parse_clip_loop, parse_groove_settings};
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream, parse_scale_info};
use crate::schema::normalize_color_index;

/// Parses an already-opened `<MidiClip>` element.
pub(crate) fn parse_midi_clip<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &ParseContext,
) -> Result<AlsMidiClip, AlsError> {
    let mut clip = AlsMidiClip {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        time: open_attrs.attr_f64("Time").unwrap_or(0.0),
        ..AlsMidiClip::default()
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
                        "GrooveSettings" => {
                            clip.groove_id = parse_groove_settings(stream, false)?;
                        }
                        "ScaleInformation" => {
                            clip.scale = parse_scale_info(stream, false)?;
                        }
                        "Envelopes" => {
                            clip.clip_envelopes = parse_clip_envelopes(stream, false)?;
                        }
                        "Notes" => {
                            parse_midi_notes_block(
                                stream,
                                &mut clip.notes,
                                &mut clip.per_note_events,
                            )?;
                        }
                        "TimeSignature"
                        | "ScrollerTimePreserver"
                        | "TimeSelection"
                        | "FollowAction"
                        | "Grid"
                        | "ExpressionGrid" => stream.skip_element()?,
                        _ => {
                            apply_midi_clip_scalar(&name, &attrs, ctx.live_major, &mut clip);
                            depth += 1;
                        }
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_midi_clip_scalar(&name, &attrs, ctx.live_major, &mut clip);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MidiClip>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(clip)
}

fn apply_midi_clip_scalar(
    tag: &str,
    attrs: &[(String, String)],
    live_major: Option<u32>,
    clip: &mut AlsMidiClip,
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
        "IsInKey" => {
            if let Some(v) = attrs.value_bool() {
                clip.is_in_key = v;
            }
        }
        "BankSelectCoarse" => {
            if let Some(v) = attrs.value_i32()
                && (0..=127).contains(&v)
            {
                clip.bank_select_coarse = u8::try_from(v).ok();
            }
        }
        "BankSelectFine" => {
            if let Some(v) = attrs.value_i32()
                && (0..=127).contains(&v)
            {
                clip.bank_select_fine = u8::try_from(v).ok();
            }
        }
        "ProgramChange" => {
            if let Some(v) = attrs.value_i32()
                && (0..=127).contains(&v)
            {
                clip.program_change = u8::try_from(v).ok();
            }
        }
        _ => {}
    }
}

fn parse_midi_notes_block<R: BufRead>(
    stream: &mut XmlStream<R>,
    notes_out: &mut Vec<AlsMidiNote>,
    mpe_out: &mut Vec<AlsPerNoteEventList>,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => match name.as_str() {
                "KeyTrack" => parse_key_track(stream, notes_out)?,
                "PerNoteEventList" => {
                    mpe_out.push(parse_per_note_event_list(stream, &attrs, false)?);
                }
                _ => depth += 1,
            },
            StreamEvent::Empty { name, attrs } => {
                if name == "PerNoteEventList" {
                    mpe_out.push(parse_per_note_event_list(stream, &attrs, true)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MidiClip><Notes>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

/// Parses one `<KeyTrack>`, buffering its `<MidiNoteEvent>`s until `<MidiKey Value="..."/>`
/// (which Ableton writes after `<Notes>`) is seen.
fn parse_key_track<R: BufRead>(
    stream: &mut XmlStream<R>,
    notes_out: &mut Vec<AlsMidiNote>,
) -> Result<(), AlsError> {
    let mut pending: Vec<AlsMidiNote> = Vec::new();
    let mut midi_key: u8 = 60;
    let mut depth: usize = 1;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "MidiNoteEvent" {
                    if let Some(note) = parse_midi_note_attrs(&attrs) {
                        pending.push(note);
                    }
                } else if depth == 1
                    && name == "MidiKey"
                    && let Some(k) = attrs.value_u32().and_then(|v| u8::try_from(v).ok())
                {
                    midi_key = k;
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "MidiNoteEvent" {
                    if let Some(note) = parse_midi_note_attrs(&attrs) {
                        pending.push(note);
                    }
                } else if depth == 1
                    && name == "MidiKey"
                    && let Some(k) = attrs.value_u32().and_then(|v| u8::try_from(v).ok())
                {
                    midi_key = k;
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <KeyTrack>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    for mut note in pending {
        note.key = midi_key;
        notes_out.push(note);
    }
    Ok(())
}

fn parse_midi_note_attrs(attrs: &[(String, String)]) -> Option<AlsMidiNote> {
    let time = attrs.attr_f64("Time")?;
    let duration = attrs.attr_f64("Duration")?;
    Some(AlsMidiNote {
        key: 60,
        time,
        duration,
        velocity: attrs.attr_f64("Velocity").unwrap_or(100.0),
        off_velocity: attrs.attr_f64("OffVelocity").unwrap_or(64.0),
        velocity_deviation: attrs.attr_f64("VelocityDeviation").unwrap_or(0.0),
        probability: attrs.attr_f64("Probability").unwrap_or(1.0),
        is_enabled: attrs.attr_bool("IsEnabled").unwrap_or(true),
        note_id: attrs.attr_i64("NoteId").unwrap_or(0),
    })
}

fn parse_per_note_event_list<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    is_empty: bool,
) -> Result<AlsPerNoteEventList, AlsError> {
    let mut list = AlsPerNoteEventList {
        note_id: open_attrs.attr_i64("NoteId").unwrap_or(0),
        cc: open_attrs.attr_i32("CC").unwrap_or(0),
        events: Vec::new(),
    };
    if is_empty {
        return Ok(list);
    }

    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "PerNoteEvent" {
                    push_per_note_event(&attrs, &mut list.events);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "PerNoteEvent" {
                    push_per_note_event(&attrs, &mut list.events);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <PerNoteEventList>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(list)
}

fn push_per_note_event(attrs: &[(String, String)], out: &mut Vec<AlsPerNoteEvent>) {
    if let (Some(time_offset), Some(value)) =
        (attrs.attr_f64("TimeOffset"), attrs.attr_f64("Value"))
    {
        out.push(AlsPerNoteEvent {
            time_offset,
            value,
            curve1_x: attrs.attr_f64("CurveControl1X"),
            curve1_y: attrs.attr_f64("CurveControl1Y"),
            curve2_x: attrs.attr_f64("CurveControl2X"),
            curve2_y: attrs.attr_f64("CurveControl2Y"),
        });
    }
}
