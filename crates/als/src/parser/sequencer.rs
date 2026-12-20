//! Streaming parser for track `<MainSequencer>` and `<FreezeSequencer>` blocks, including
//! arrangement audio/MIDI clips, Session View dropped-clip summaries, `MonitoringEnum`,
//! `MidiControllers` targets, and clip modulation targets.
//!
//! Owns [`parse_main_sequencer`] and [`parse_freeze_sequencer`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{
    AlsAudioClip, AlsClipKind, AlsDroppedSessionClip, AlsMidiClip, AlsMonitoringMode,
    AlsPointeeKind, AlsTrack,
};
use crate::parser::clips::{parse_audio_clip, parse_session_clip_name};
use crate::parser::midi_clip::parse_midi_clip;
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream};

/// Parses an already-opened `<MainSequencer>` block on an Audio or MIDI track.
pub(crate) fn parse_main_sequencer<R: BufRead>(
    stream: &mut XmlStream<R>,
    track: &mut AlsTrack,
    ctx: &mut ParseContext,
    dropped_session: &mut Vec<AlsDroppedSessionClip>,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "MonitoringEnum" => {
                            apply_monitoring(&attrs, track);
                            depth += 1;
                        }
                        "Sample" => {
                            parse_arranger_audio_clips(stream, &mut track.audio_clips, ctx)?;
                        }
                        "ClipTimeable" => {
                            parse_arranger_midi_clips(stream, &mut track.midi_clips, ctx)?;
                        }
                        "ClipSlotList" => {
                            parse_clip_slot_list(stream, track.id, &track.name, dropped_session)?;
                        }
                        "MidiControllers" => {
                            parse_midi_controllers(stream, ctx)?;
                        }
                        "Recorder" | "ViewData" | "SourceContext" => stream.skip_element()?,
                        other if other.ends_with("ModulationTarget") => {
                            if let Some(pid) = attrs.attr_u64("Id") {
                                ctx.record_pointee(
                                    pid,
                                    true,
                                    AlsPointeeKind::ClipModulation {
                                        target: other.to_string(),
                                    },
                                );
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
                    if name == "MonitoringEnum" {
                        apply_monitoring(&attrs, track);
                    } else if name.ends_with("ModulationTarget")
                        && let Some(pid) = attrs.attr_u64("Id")
                    {
                        ctx.record_pointee(
                            pid,
                            true,
                            AlsPointeeKind::ClipModulation { target: name },
                        );
                    }
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MainSequencer>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn apply_monitoring(attrs: &[(String, String)], track: &mut AlsTrack) {
    track.monitoring_enum = match attrs.value_i32() {
        Some(0) => AlsMonitoringMode::In,
        Some(2) => AlsMonitoringMode::Off,
        _ => AlsMonitoringMode::Auto,
    };
}

fn parse_arranger_audio_clips<R: BufRead>(
    stream: &mut XmlStream<R>,
    out: &mut Vec<AlsAudioClip>,
    ctx: &ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "AudioClip" && attrs.attr("Id").is_some() {
                    out.push(parse_audio_clip(stream, &attrs, false, ctx)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "AudioClip" && attrs.attr("Id").is_some() {
                    out.push(parse_audio_clip(stream, &attrs, true, ctx)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Sample>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_arranger_midi_clips<R: BufRead>(
    stream: &mut XmlStream<R>,
    out: &mut Vec<AlsMidiClip>,
    ctx: &ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "MidiClip" && attrs.attr("Id").is_some() {
                    out.push(parse_midi_clip(stream, &attrs, false, ctx)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "MidiClip" && attrs.attr("Id").is_some() {
                    out.push(parse_midi_clip(stream, &attrs, true, ctx)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <ClipTimeable>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_clip_slot_list<R: BufRead>(
    stream: &mut XmlStream<R>,
    track_id: i64,
    track_name: &str,
    dropped_session: &mut Vec<AlsDroppedSessionClip>,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    let mut slot_index: usize = 0;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "ClipSlot" {
                    slot_index = attrs
                        .attr_u32("Id")
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(slot_index);
                    depth += 1;
                } else if name == "AudioClip" && attrs.attr("Id").is_some() {
                    let clip_name = parse_session_clip_name(stream, false)?;
                    dropped_session.push(AlsDroppedSessionClip {
                        track_id,
                        track_name: track_name.to_string(),
                        slot_index,
                        kind: AlsClipKind::Audio,
                        clip_name,
                    });
                } else if name == "MidiClip" && attrs.attr("Id").is_some() {
                    let clip_name = parse_session_clip_name(stream, false)?;
                    dropped_session.push(AlsDroppedSessionClip {
                        track_id,
                        track_name: track_name.to_string(),
                        slot_index,
                        kind: AlsClipKind::Midi,
                        clip_name,
                    });
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "AudioClip" && attrs.attr("Id").is_some() {
                    dropped_session.push(AlsDroppedSessionClip {
                        track_id,
                        track_name: track_name.to_string(),
                        slot_index,
                        kind: AlsClipKind::Audio,
                        clip_name: String::new(),
                    });
                } else if name == "MidiClip" && attrs.attr("Id").is_some() {
                    dropped_session.push(AlsDroppedSessionClip {
                        track_id,
                        track_name: track_name.to_string(),
                        slot_index,
                        kind: AlsClipKind::Midi,
                        clip_name: String::new(),
                    });
                }
            }
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "ClipSlot" {
                    slot_index += 1;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <ClipSlotList>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_midi_controllers<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &mut ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1
                    && let Some(cc) = name
                        .strip_prefix("ControllerTargets.")
                        .and_then(|s| s.parse::<u32>().ok())
                    && let Some(pid) = attrs.attr_u64("Id")
                {
                    ctx.record_pointee(
                        pid,
                        false,
                        AlsPointeeKind::ClipMidiController { controller: cc },
                    );
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1
                    && let Some(cc) = name
                        .strip_prefix("ControllerTargets.")
                        .and_then(|s| s.parse::<u32>().ok())
                    && let Some(pid) = attrs.attr_u64("Id")
                {
                    ctx.record_pointee(
                        pid,
                        false,
                        AlsPointeeKind::ClipMidiController { controller: cc },
                    );
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MidiControllers>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

/// Parses an already-opened `<FreezeSequencer>` block collecting frozen audio clips.
pub(crate) fn parse_freeze_sequencer<R: BufRead>(
    stream: &mut XmlStream<R>,
    freeze_clips: &mut Vec<AlsAudioClip>,
    ctx: &ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "AudioClip" && attrs.attr("Id").is_some() {
                    freeze_clips.push(parse_audio_clip(stream, &attrs, false, ctx)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if name == "AudioClip" && attrs.attr("Id").is_some() {
                    freeze_clips.push(parse_audio_clip(stream, &attrs, true, ctx)?);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <FreezeSequencer>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}
