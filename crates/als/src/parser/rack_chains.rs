//! Streaming parser for rack branches (`<Branches>` / `<ReturnBranches>`), drum pad info,
//! key/velocity/chain zones, and branch `MixerDevice` controls.
//!
//! Owns [`parse_branches_container`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{
    AlsDevice, AlsDevicePathSegment, AlsDrumPadInfo, AlsMixerParam, AlsPointeeKind, AlsRackChain,
    AlsRackChainMixer, AlsZoneRange,
};
use crate::parser::devices::parse_device_chain;
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream, parse_zone_range};
use crate::schema::normalize_color_index;

/// Parses an already-opened `<Branches>` or `<ReturnBranches>` rack container.
pub(crate) fn parse_branches_container<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_return: bool,
    ctx: &mut ParseContext,
) -> Result<Vec<AlsRackChain>, AlsError> {
    let mut chains = Vec::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 && name.ends_with("Branch") {
                    let chain_idx = chains.len();
                    let seg = if is_return {
                        AlsDevicePathSegment::ReturnChain(chain_idx)
                    } else {
                        AlsDevicePathSegment::Chain(chain_idx)
                    };
                    ctx.device_path.push(seg);
                    let chain = parse_single_branch(stream, &attrs, ctx)?;
                    ctx.device_path.pop();
                    chains.push(chain);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside rack branches".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(chains)
}

fn parse_single_branch<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
    ctx: &mut ParseContext,
) -> Result<AlsRackChain, AlsError> {
    let mut chain = AlsRackChain {
        id: open_attrs.attr_i64("Id").unwrap_or(0),
        ..AlsRackChain::default()
    };

    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "Name" => chain.name = parse_branch_name(stream)?,
                        "BranchSelectorRange" => {
                            chain.chain_range = Some(parse_zone_range(stream, false)?);
                        }
                        "ZoneSettings" => {
                            let (key_r, vel_r) = parse_zone_settings(stream)?;
                            chain.key_range = key_r;
                            chain.velocity_range = vel_r;
                        }
                        "BranchInfo" => {
                            chain.drum_pad = Some(parse_drum_branch_info(stream)?);
                        }
                        "MixerDevice" => {
                            let solo = chain.mixer.solo;
                            chain.mixer = parse_branch_mixer(stream, ctx)?;
                            chain.mixer.solo = solo;
                        }
                        "DeviceChain" => {
                            chain.devices = parse_branch_device_chain(stream, ctx)?;
                        }
                        "SourceContext" | "ViewData" => stream.skip_element()?,
                        _ => {
                            apply_branch_scalar(&name, &attrs, ctx.live_major, &mut chain);
                            depth += 1;
                        }
                    }
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_branch_scalar(&name, &attrs, ctx.live_major, &mut chain);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside rack branch".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(chain)
}

fn apply_branch_scalar(
    tag: &str,
    attrs: &[(String, String)],
    live_major: Option<u32>,
    chain: &mut AlsRackChain,
) {
    match tag {
        "IsSoloed" => {
            if let Some(v) = attrs.value_bool() {
                chain.mixer.solo = v;
            }
        }
        "Color" | "ColorIndex" => {
            if let Some(raw) = attrs.value_i64()
                && let Some(idx) = normalize_color_index(tag, raw, live_major)
            {
                chain.color_index = Some(idx);
            }
        }
        "Name" => {
            if let Some(v) = attrs.value()
                && !v.is_empty()
            {
                chain.name = v.to_string();
            }
        }
        _ => {}
    }
}

fn parse_branch_name<R: BufRead>(stream: &mut XmlStream<R>) -> Result<String, AlsError> {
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
                    "unexpected EOF inside branch <Name>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(if !effective.is_empty() {
        effective
    } else {
        user
    })
}

fn parse_zone_settings<R: BufRead>(
    stream: &mut XmlStream<R>,
) -> Result<(Option<AlsZoneRange>, Option<AlsZoneRange>), AlsError> {
    let mut key_range = None;
    let mut vel_range = None;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 {
                    match name.as_str() {
                        "KeyRange" => key_range = Some(parse_zone_range(stream, false)?),
                        "VelocityRange" => vel_range = Some(parse_zone_range(stream, false)?),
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
                    "unexpected EOF inside <ZoneSettings>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok((key_range, vel_range))
}

fn parse_drum_branch_info<R: BufRead>(
    stream: &mut XmlStream<R>,
) -> Result<AlsDrumPadInfo, AlsError> {
    let mut pad = AlsDrumPadInfo::default();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_drum_pad_field(&name, &attrs, &mut pad);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_drum_pad_field(&name, &attrs, &mut pad);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <BranchInfo>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(pad)
}

fn apply_drum_pad_field(tag: &str, attrs: &[(String, String)], pad: &mut AlsDrumPadInfo) {
    let Some(v) = attrs.value_u32().and_then(|n| u8::try_from(n).ok()) else {
        return;
    };
    match tag {
        "ReceivingNote" => pad.receiving_note = v,
        "SendingNote" => pad.sending_note = v,
        "ChokeGroup" => pad.choke_group = v,
        _ => {}
    }
}

fn parse_branch_mixer<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &mut ParseContext,
) -> Result<AlsRackChainMixer, AlsError> {
    let mut mixer = AlsRackChainMixer::default();
    let mut depth: usize = 1;
    let mut active_param: Option<AlsMixerParam> = None;
    let mut in_send_infos = false;
    let mut in_send = false;
    let mut current_send_idx: usize = 0;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                match (depth, name.as_str()) {
                    (1, "Volume") => active_param = Some(AlsMixerParam::Volume),
                    (1, "Panorama" | "Pan") => active_param = Some(AlsMixerParam::Pan),
                    (1, "Speaker") => active_param = Some(AlsMixerParam::Speaker),
                    (1, "SendInfos") => {
                        in_send_infos = true;
                        current_send_idx = 0;
                    }
                    (2, "AudioBranchSendInfo") if in_send_infos => {
                        mixer.sends.push(0.000_316_227_757_1);
                    }
                    (3, "Send") if in_send_infos => in_send = true,
                    (2, _) if active_param.is_some() => {
                        apply_branch_mixer_child(
                            active_param.as_ref(),
                            &name,
                            &attrs,
                            &mut mixer,
                            ctx,
                        );
                    }
                    (4, _) if in_send => {
                        apply_branch_send_child(current_send_idx, &name, &attrs, &mut mixer, ctx);
                    }
                    _ => {}
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => match (depth, name.as_str()) {
                (2, _) if active_param.is_some() => {
                    apply_branch_mixer_child(active_param.as_ref(), &name, &attrs, &mut mixer, ctx);
                }
                (4, _) if in_send => {
                    apply_branch_send_child(current_send_idx, &name, &attrs, &mut mixer, ctx);
                }
                _ => {}
            },
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 {
                    active_param = None;
                    if name == "SendInfos" {
                        in_send_infos = false;
                    }
                } else if depth == 2 && name == "AudioBranchSendInfo" {
                    current_send_idx += 1;
                } else if depth == 3 && name == "Send" {
                    in_send = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside rack <MixerDevice>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(mixer)
}

fn apply_branch_mixer_child(
    param: Option<&AlsMixerParam>,
    tag: &str,
    attrs: &[(String, String)],
    mixer: &mut AlsRackChainMixer,
    ctx: &mut ParseContext,
) {
    let Some(param) = param else {
        return;
    };
    match tag {
        "Manual" => match param {
            AlsMixerParam::Volume => {
                if let Some(v) = attrs.value_f64() {
                    mixer.volume = v;
                }
            }
            AlsMixerParam::Pan => {
                if let Some(v) = attrs.value_f64() {
                    mixer.pan = v;
                }
            }
            AlsMixerParam::Speaker => {
                if let Some(v) = attrs.value_bool() {
                    mixer.speaker = v;
                }
            }
            _ => {}
        },
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    pid,
                    tag == "ModulationTarget",
                    AlsPointeeKind::RackChainMixer {
                        device_path: ctx.device_path.clone(),
                        param: param.clone(),
                    },
                );
            }
        }
        _ => {}
    }
}

fn apply_branch_send_child(
    send_idx: usize,
    tag: &str,
    attrs: &[(String, String)],
    mixer: &mut AlsRackChainMixer,
    ctx: &mut ParseContext,
) {
    match tag {
        "Manual" => {
            if let Some(v) = attrs.value_f64()
                && let Some(slot) = mixer.sends.get_mut(send_idx)
            {
                *slot = v;
            }
        }
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    pid,
                    tag == "ModulationTarget",
                    AlsPointeeKind::RackChainSend {
                        device_path: ctx.device_path.clone(),
                        send_index: send_idx,
                    },
                );
            }
        }
        _ => {}
    }
}

/// Parses a branch's `<DeviceChain>`, descending through `*DeviceChain/<Devices>`.
fn parse_branch_device_chain<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &mut ParseContext,
) -> Result<Vec<AlsDevice>, AlsError> {
    let mut devices = Vec::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if name == "Devices" {
                    devices = parse_device_chain(stream, false, ctx)?;
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside rack branch <DeviceChain>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(devices)
}
