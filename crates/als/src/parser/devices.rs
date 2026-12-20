//! Streaming parser for `<Devices>` chains, device bypass (`<On>`), and `<SideChain>` routings.
//!
//! Owns [`parse_device_chain`], [`parse_device_on`], and [`parse_sidechain`]. Delegates hosted
//! plugins to [`crate::parser::plugins`], recursive racks to [`crate::parser::racks`], and native
//! / M4L devices to [`crate::parser::native_device`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsDevice, AlsDevicePathSegment, AlsPointeeKind, AlsRackKind, AlsSidechain};
use crate::parser::native_device::{parse_native_device, parse_unknown_device};
use crate::parser::plugins::parse_plugin_device;
use crate::parser::racks::parse_rack;
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream};
use crate::schema::PLUGIN_HOST_TAGS;

/// Parses an already-opened `<Devices>` element, returning all devices in chain order.
pub(crate) fn parse_device_chain<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<Vec<AlsDevice>, AlsError> {
    let mut devices = Vec::new();
    if is_empty {
        return Ok(devices);
    }

    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && attrs.attr("Id").is_some() {
                    let dev_idx = devices.len();
                    ctx.device_path.push(AlsDevicePathSegment::Device(dev_idx));
                    let dev = parse_single_device(stream, &name, &attrs, false, ctx)?;
                    ctx.device_path.pop();
                    devices.push(dev);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 && attrs.attr("Id").is_some() {
                    let dev_idx = devices.len();
                    ctx.device_path.push(AlsDevicePathSegment::Device(dev_idx));
                    let dev = parse_single_device(stream, &name, &attrs, true, ctx)?;
                    ctx.device_path.pop();
                    devices.push(dev);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <Devices>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(devices)
}

fn parse_single_device<R: BufRead>(
    stream: &mut XmlStream<R>,
    tag: &str,
    attrs: &[(String, String)],
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<AlsDevice, AlsError> {
    if let Some(rack_kind) = rack_kind_for_tag(tag) {
        return parse_rack(stream, rack_kind, attrs, is_empty, ctx);
    }
    if PLUGIN_HOST_TAGS.contains(&tag) {
        return parse_plugin_device(stream, tag, attrs, is_empty, ctx);
    }
    if tag.starts_with("MxDevice") {
        return parse_unknown_device(stream, tag, attrs, is_empty, ctx);
    }
    parse_native_device(stream, tag, attrs, is_empty, ctx)
}

fn rack_kind_for_tag(tag: &str) -> Option<AlsRackKind> {
    match tag {
        "AudioEffectGroupDevice" => Some(AlsRackKind::AudioEffect),
        "InstrumentGroupDevice" => Some(AlsRackKind::Instrument),
        "MidiEffectGroupDevice" => Some(AlsRackKind::MidiEffect),
        "DrumGroupDevice" => Some(AlsRackKind::Drum),
        _ => None,
    }
}

/// Parses an `<On>` block on any device, returning `bypassed = !manual` and recording pointees
/// and macro mappings.
pub(crate) fn parse_device_on<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
    device_tag: &str,
    ctx: &mut ParseContext,
) -> Result<bool, AlsError> {
    if is_empty {
        return Ok(false);
    }
    let mut on = true;
    let mut min = 0.0_f64;
    let mut max = 127.0_f64;
    let mut macro_idx: Option<usize> = None;
    let mut depth: usize = 1;
    let mut in_range = false;
    let mut in_key_midi = false;
    let mut key_midi_channel: Option<i32> = None;
    let mut key_midi_cc: Option<i32> = None;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                handle_on_tag(
                    depth,
                    &name,
                    &attrs,
                    &mut on,
                    &mut min,
                    &mut max,
                    &mut in_range,
                    &mut in_key_midi,
                    &mut key_midi_channel,
                    &mut key_midi_cc,
                    ctx,
                );
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                handle_on_tag(
                    depth,
                    &name,
                    &attrs,
                    &mut on,
                    &mut min,
                    &mut max,
                    &mut in_range,
                    &mut in_key_midi,
                    &mut key_midi_channel,
                    &mut key_midi_cc,
                    ctx,
                );
            }
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1
                    && matches!(
                        name.as_str(),
                        "MidiControllerRange" | "MidiCCOnOffThresholds"
                    )
                {
                    in_range = false;
                } else if depth == 1 && name == "KeyMidi" {
                    if key_midi_channel == Some(16)
                        && let Some(cc) = key_midi_cc.and_then(|c| usize::try_from(c).ok())
                    {
                        macro_idx = Some(cc);
                    }
                    in_key_midi = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside device <On>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    if let Some(m) = macro_idx {
        ctx.record_macro_mapping(m, device_tag, "On".to_string(), min, max);
    }
    Ok(!on)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared tag handler for Start/Empty events inside <On>"
)]
fn handle_on_tag(
    depth: usize,
    tag: &str,
    attrs: &[(String, String)],
    on: &mut bool,
    min: &mut f64,
    max: &mut f64,
    in_range: &mut bool,
    in_key_midi: &mut bool,
    key_midi_channel: &mut Option<i32>,
    key_midi_cc: &mut Option<i32>,
    ctx: &mut ParseContext,
) {
    match (depth, tag) {
        (1, "Manual") => {
            if let Some(v) = attrs.value_bool() {
                *on = v;
            }
        }
        (1, "AutomationTarget" | "ModulationTarget") => {
            if let Some(id) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    id,
                    tag == "ModulationTarget",
                    AlsPointeeKind::DeviceBypass {
                        device_path: ctx.device_path.clone(),
                    },
                );
            }
        }
        (1, "MidiControllerRange" | "MidiCCOnOffThresholds") => *in_range = true,
        (1, "KeyMidi") => {
            *in_key_midi = true;
            *key_midi_channel = None;
            *key_midi_cc = None;
        }
        (2, "Min") if *in_range => {
            if let Some(v) = attrs.value_f64() {
                *min = v;
            }
        }
        (2, "Max") if *in_range => {
            if let Some(v) = attrs.value_f64() {
                *max = v;
            }
        }
        (2, "Channel") if *in_key_midi => *key_midi_channel = attrs.value_i32(),
        (2, "NoteOrController") if *in_key_midi => *key_midi_cc = attrs.value_i32(),
        _ => {}
    }
}

/// Parses a `<SideChain>` element on a native device or hosted plugin.
pub(crate) fn parse_sidechain<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
    device_tag: &str,
    ctx: &mut ParseContext,
) -> Result<AlsSidechain, AlsError> {
    let mut sc = AlsSidechain::default();
    if is_empty {
        return Ok(sc);
    }

    let mut depth: usize = 1;
    let mut in_on_off = false;
    let mut in_routable = false;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name == "OnOff" {
                    in_on_off = true;
                } else if depth == 2 && name == "Routable" {
                    in_routable = true;
                } else {
                    handle_sidechain_leaf(
                        depth,
                        &name,
                        &attrs,
                        in_on_off,
                        in_routable,
                        device_tag,
                        &mut sc,
                        ctx,
                    );
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                handle_sidechain_leaf(
                    depth,
                    &name,
                    &attrs,
                    in_on_off,
                    in_routable,
                    device_tag,
                    &mut sc,
                    ctx,
                );
            }
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "OnOff" {
                    in_on_off = false;
                } else if depth == 2 && name == "Routable" {
                    in_routable = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <SideChain>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(sc)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared leaf handler for Start/Empty inside <SideChain>"
)]
fn handle_sidechain_leaf(
    depth: usize,
    tag: &str,
    attrs: &[(String, String)],
    in_on_off: bool,
    in_routable: bool,
    device_tag: &str,
    sc: &mut AlsSidechain,
    ctx: &mut ParseContext,
) {
    match (depth, tag) {
        (2, "Manual") if in_on_off => {
            if let Some(v) = attrs.value_bool() {
                sc.enabled = v;
            }
        }
        (2, "AutomationTarget") if in_on_off => {
            if let Some(id) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    id,
                    false,
                    AlsPointeeKind::NativeDeviceParam {
                        device_path: ctx.device_path.clone(),
                        device_tag: device_tag.to_string(),
                        param_path: "SideChain/OnOff".to_string(),
                    },
                );
            }
        }
        (3, "Target") if in_routable => {
            if let Some(v) = attrs.value() {
                sc.target = v.to_string();
            }
        }
        (3, "UpperDisplayString") if in_routable => {
            if let Some(v) = attrs.value() {
                sc.upper_display = v.to_string();
            }
        }
        (3, "LowerDisplayString") if in_routable => {
            if let Some(v) = attrs.value() {
                sc.lower_display = v.to_string();
            }
        }
        _ => {}
    }
}
