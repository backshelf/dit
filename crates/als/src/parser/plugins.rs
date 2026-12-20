//! Streaming parser for hosted third-party plugin devices (`PluginDevice`, `AuPluginDevice`,
//! `VstPluginDevice`), plugin descriptors, state hex blobs, and `<ParameterList>` parameters.
//!
//! Owns [`parse_plugin_device`].

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsDevice, AlsPluginParam, AlsPointeeKind};
use crate::parser::devices::{parse_device_on, parse_sidechain};
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginFormat {
    Vst3,
    Au,
    Vst2,
}

#[derive(Default)]
struct PluginInfoAccum {
    format: Option<PluginFormat>,
    name: String,
    vendor: Option<String>,
    uid_fields: [i32; 4],
    device_type: Option<i32>,
    comp_type: u32,
    comp_subtype: u32,
    comp_manu: u32,
    unique_id: Option<i32>,
    proc_state_hex: Option<String>,
    ctrl_state_hex: Option<String>,
    buffer_hex: Option<String>,
    is_placeholder: bool,
}

/// Parses an already-opened `PluginDevice`, `AuPluginDevice`, or `VstPluginDevice`.
pub(crate) fn parse_plugin_device<R: BufRead>(
    stream: &mut XmlStream<R>,
    tag: &str,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<AlsDevice, AlsError> {
    let id = open_attrs.attr_i64("Id").unwrap_or(0);
    if is_empty {
        return Ok(AlsDevice::Unknown {
            id,
            tag: tag.to_string(),
            user_name: String::new(),
            bypassed: false,
            sample_refs: Vec::new(),
            raw_xml: Vec::new(),
        });
    }

    let mut user_name = String::new();
    let mut bypassed = false;
    let mut info = PluginInfoAccum::default();
    let mut params = Vec::new();
    let mut sidechain = None;
    let mut param_pointee_ids: Vec<u64> = Vec::new();

    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    match name.as_str() {
                        "On" => bypassed = parse_device_on(stream, false, tag, ctx)?,
                        "PluginDesc" => parse_plugin_desc(stream, &mut info)?,
                        "ParameterList" => {
                            parse_plugin_params(
                                stream,
                                tag,
                                &info.name,
                                &mut params,
                                &mut param_pointee_ids,
                                ctx,
                            )?;
                        }
                        "SideChain" => {
                            sidechain = Some(parse_sidechain(stream, false, tag, ctx)?);
                        }
                        "SourceContext" | "ViewData" | "MpeSettings" => stream.skip_element()?,
                        "UserName" => {
                            if let Some(v) = attrs.value() {
                                user_name = v.to_string();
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
                if depth == 1
                    && name == "UserName"
                    && let Some(v) = attrs.value()
                {
                    user_name = v.to_string();
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(format!(
                    "unexpected EOF inside <{tag}>"
                )));
            }
            StreamEvent::Text(_) => {}
        }
    }

    if !info.name.is_empty() {
        for pid in param_pointee_ids {
            if let Some(entry) = ctx.pointee_table.get_mut(&pid)
                && let AlsPointeeKind::PluginParam { plugin_name, .. } = &mut entry.kind
                && plugin_name.is_empty()
            {
                plugin_name.clone_from(&info.name);
            }
        }
    }

    match info.format {
        Some(PluginFormat::Vst3) => Ok(AlsDevice::Vst3Plugin {
            id,
            user_name,
            name: info.name,
            vendor: info.vendor,
            uid_fields: info.uid_fields,
            device_type: info.device_type,
            proc_state_hex: info.proc_state_hex,
            ctrl_state_hex: info.ctrl_state_hex,
            params,
            sidechain,
            bypassed,
            is_placeholder: info.is_placeholder,
        }),
        Some(PluginFormat::Au) => Ok(AlsDevice::AuPlugin {
            id,
            user_name,
            name: info.name,
            vendor: info.vendor,
            comp_type: info.comp_type,
            comp_subtype: info.comp_subtype,
            comp_manu: info.comp_manu,
            buffer_hex: info.buffer_hex,
            params,
            sidechain,
            bypassed,
            is_placeholder: info.is_placeholder,
        }),
        Some(PluginFormat::Vst2) => Ok(AlsDevice::Vst2Plugin {
            id,
            user_name,
            name: info.name,
            vendor: info.vendor,
            unique_id: info.unique_id,
            buffer_hex: info.buffer_hex,
            params,
            sidechain,
            bypassed,
            is_placeholder: info.is_placeholder,
        }),
        None => Ok(AlsDevice::Unknown {
            id,
            tag: tag.to_string(),
            user_name,
            bypassed,
            sample_refs: Vec::new(),
            raw_xml: Vec::new(),
        }),
    }
}

fn parse_plugin_desc<R: BufRead>(
    stream: &mut XmlStream<R>,
    info: &mut PluginInfoAccum,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 {
                    match name.as_str() {
                        "Vst3PluginInfo" => {
                            info.format = Some(PluginFormat::Vst3);
                            parse_plugin_info_block(stream, info)?;
                        }
                        "AuPluginInfo" => {
                            info.format = Some(PluginFormat::Au);
                            parse_plugin_info_block(stream, info)?;
                        }
                        "VstPluginInfo" => {
                            info.format = Some(PluginFormat::Vst2);
                            parse_plugin_info_block(stream, info)?;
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
                    "unexpected EOF inside <PluginDesc>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_plugin_info_block<R: BufRead>(
    stream: &mut XmlStream<R>,
    info: &mut PluginInfoAccum,
) -> Result<(), AlsError> {
    #[derive(Clone, Copy)]
    enum BlobTarget {
        ProcState,
        CtrlState,
        Buffer,
    }

    let mut depth: usize = 1;
    let mut in_uid = false;
    let mut active_blob: Option<(BlobTarget, String)> = None;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_plugin_info_direct(&name, &attrs, info);
                    if name == "Uid" {
                        in_uid = true;
                    }
                } else if depth == 2 && in_uid {
                    apply_uid_field(&name, &attrs, &mut info.uid_fields);
                } else if depth == 3 {
                    match name.as_str() {
                        "ProcessorState" => {
                            active_blob = Some((BlobTarget::ProcState, String::new()));
                        }
                        "ControllerState" => {
                            active_blob = Some((BlobTarget::CtrlState, String::new()));
                        }
                        "Buffer" => {
                            active_blob = Some((BlobTarget::Buffer, String::new()));
                        }
                        _ => {}
                    }
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_plugin_info_direct(&name, &attrs, info);
                } else if depth == 2 && in_uid {
                    apply_uid_field(&name, &attrs, &mut info.uid_fields);
                }
            }
            StreamEvent::Text(text) => {
                if let Some((_, ref mut buf)) = active_blob {
                    for b in text.bytes() {
                        if !b.is_ascii_whitespace() {
                            buf.push(b as char);
                        }
                    }
                }
            }
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "Uid" {
                    in_uid = false;
                } else if depth == 3
                    && let Some((target, hex_str)) = active_blob.take()
                    && !hex_str.is_empty()
                {
                    match target {
                        BlobTarget::ProcState => info.proc_state_hex = Some(hex_str),
                        BlobTarget::CtrlState => info.ctrl_state_hex = Some(hex_str),
                        BlobTarget::Buffer => info.buffer_hex = Some(hex_str),
                    }
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside plugin info block".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn apply_plugin_info_direct(tag: &str, attrs: &[(String, String)], info: &mut PluginInfoAccum) {
    match tag {
        "Name" | "PlugName" => {
            if let Some(v) = attrs.value()
                && !v.is_empty()
            {
                info.name = v.to_string();
            }
        }
        "Manufacturer" => {
            if let Some(v) = attrs.value()
                && !v.is_empty()
            {
                info.vendor = Some(v.to_string());
            }
        }
        "DeviceType" => info.device_type = attrs.value_i32(),
        "ComponentType" => {
            if let Some(v) = attrs.value_u32() {
                info.comp_type = v;
            }
        }
        "ComponentSubType" => {
            if let Some(v) = attrs.value_u32() {
                info.comp_subtype = v;
            }
        }
        "ComponentManufacturer" => {
            if let Some(v) = attrs.value_u32() {
                info.comp_manu = v;
            }
        }
        "UniqueId" => info.unique_id = attrs.value_i32(),
        "IsPlaceholderDevice" | "IsUnusable" if attrs.value_bool() == Some(true) => {
            info.is_placeholder = true;
        }
        _ => {}
    }
}

fn apply_uid_field(tag: &str, attrs: &[(String, String)], uid_fields: &mut [i32; 4]) {
    let Some(v) = attrs.value_i32() else {
        return;
    };
    match tag {
        "Fields.0" => uid_fields[0] = v,
        "Fields.1" => uid_fields[1] = v,
        "Fields.2" => uid_fields[2] = v,
        "Fields.3" => uid_fields[3] = v,
        _ => {}
    }
}

fn parse_plugin_params<R: BufRead>(
    stream: &mut XmlStream<R>,
    device_tag: &str,
    plugin_name: &str,
    params_out: &mut Vec<AlsPluginParam>,
    pointee_ids_out: &mut Vec<u64>,
    ctx: &mut ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 && name == "PluginFloatParameter" {
                    let param = parse_single_plugin_param(
                        stream,
                        device_tag,
                        plugin_name,
                        pointee_ids_out,
                        ctx,
                    )?;
                    params_out.push(param);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <ParameterList>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_single_plugin_param<R: BufRead>(
    stream: &mut XmlStream<R>,
    device_tag: &str,
    plugin_name: &str,
    pointee_ids_out: &mut Vec<u64>,
    ctx: &mut ParseContext,
) -> Result<AlsPluginParam, AlsError> {
    let mut param = AlsPluginParam {
        parameter_id: -1,
        name: String::new(),
        value: 0.0,
        min: None,
        max: None,
    };
    let mut depth: usize = 1;
    let mut in_val = false;
    let mut in_range = false;
    let mut in_key_midi = false;
    let mut km_channel: Option<i32> = None;
    let mut km_cc: Option<i32> = None;
    let mut macro_idx: Option<usize> = None;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                handle_plugin_param_tag(
                    depth,
                    &name,
                    &attrs,
                    plugin_name,
                    &mut param,
                    pointee_ids_out,
                    &mut in_val,
                    &mut in_range,
                    &mut in_key_midi,
                    &mut km_channel,
                    &mut km_cc,
                    ctx,
                );
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                handle_plugin_param_tag(
                    depth,
                    &name,
                    &attrs,
                    plugin_name,
                    &mut param,
                    pointee_ids_out,
                    &mut in_val,
                    &mut in_range,
                    &mut in_key_midi,
                    &mut km_channel,
                    &mut km_cc,
                    ctx,
                );
            }
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "ParameterValue" {
                    in_val = false;
                } else if depth == 2
                    && matches!(
                        name.as_str(),
                        "MidiControllerRange" | "MidiCCOnOffThresholds"
                    )
                {
                    in_range = false;
                } else if depth == 2 && name == "KeyMidi" {
                    if km_channel == Some(16)
                        && let Some(cc) = km_cc.and_then(|c| usize::try_from(c).ok())
                    {
                        macro_idx = Some(cc);
                    }
                    in_key_midi = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <PluginFloatParameter>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    if let Some(m) = macro_idx {
        let label = if param.name.is_empty() {
            format!("ParameterId:{}", param.parameter_id)
        } else {
            param.name.clone()
        };
        ctx.record_macro_mapping(
            m,
            device_tag,
            label,
            param.min.unwrap_or(0.0),
            param.max.unwrap_or(1.0),
        );
    }

    Ok(param)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared tag handler for Start/Empty events inside <PluginFloatParameter>"
)]
fn handle_plugin_param_tag(
    depth: usize,
    tag: &str,
    attrs: &[(String, String)],
    plugin_name: &str,
    param: &mut AlsPluginParam,
    pointee_ids_out: &mut Vec<u64>,
    in_val: &mut bool,
    in_range: &mut bool,
    in_key_midi: &mut bool,
    km_channel: &mut Option<i32>,
    km_cc: &mut Option<i32>,
    ctx: &mut ParseContext,
) {
    match (depth, tag) {
        (1, "ParameterName") => {
            if let Some(v) = attrs.value() {
                param.name = v.to_string();
            }
        }
        (1, "ParameterId") => {
            if let Some(v) = attrs.value_i32() {
                param.parameter_id = v;
            }
        }
        (1, "ParameterValue") => *in_val = true,
        (2, "Manual") if *in_val => {
            if let Some(v) = attrs.value_f64() {
                param.value = v;
            }
        }
        (2, "AutomationTarget" | "ModulationTarget") if *in_val => {
            if let Some(pid) = attrs.attr_u64("Id") {
                pointee_ids_out.push(pid);
                ctx.record_pointee(
                    pid,
                    tag == "ModulationTarget",
                    AlsPointeeKind::PluginParam {
                        device_path: ctx.device_path.clone(),
                        plugin_name: plugin_name.to_string(),
                        parameter_id: param.parameter_id,
                        parameter_name: param.name.clone(),
                    },
                );
            }
        }
        (2, "MidiControllerRange" | "MidiCCOnOffThresholds") if *in_val => *in_range = true,
        (2, "KeyMidi") if *in_val => {
            *in_key_midi = true;
            *km_channel = None;
            *km_cc = None;
        }
        (3, "Min") if *in_range => param.min = attrs.value_f64(),
        (3, "Max") if *in_range => param.max = attrs.value_f64(),
        (3, "Channel") if *in_key_midi => *km_channel = attrs.value_i32(),
        (3, "NoteOrController") if *in_key_midi => *km_cc = attrs.value_i32(),
        _ => {}
    }
}
