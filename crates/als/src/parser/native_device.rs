//! Streaming parser for native Ableton stock devices and Max for Live (`MxDevice*`) / unknown
//! devices.
//!
//! Owns [`parse_native_device`] and [`parse_unknown_device`].

use std::collections::BTreeMap;
use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsDevice, AlsParamValue, AlsPointeeKind};
use crate::parser::devices::{parse_device_on, parse_sidechain};
use crate::parser::media::{FileRefBuilder, parse_file_ref, parse_sample_ref};
use crate::parser::stream::{AttrsExt, ParseContext, StreamEvent, XmlStream};

/// Bookkeeping tags inside native devices excluded from `AlsDevice::Native::params`.
const IGNORED_NATIVE_TAGS: &[&str] = &[
    "LomId",
    "LomIdView",
    "IsExpanded",
    "BreakoutIsExpanded",
    "ModulationSourceCount",
    "ParametersListWrapper",
    "Pointee",
    "LastSelectedTimeableIndex",
    "LastSelectedClipEnvelopeIndex",
    "LastPresetRef",
    "LockedScripts",
    "IsFolded",
    "ShouldShowPresetName",
    "Annotation",
    "SourceContext",
    "ViewData",
    "OverwriteProtectionNumber",
    "MpePitchBendUsesTuning",
    "PresetRef",
];

/// Parses a native Ableton stock device (`AutoFilter2`, `GlueCompressor`, `OriginalSimpler`, etc.).
pub(crate) fn parse_native_device<R: BufRead>(
    stream: &mut XmlStream<R>,
    tag: &str,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<AlsDevice, AlsError> {
    let id = open_attrs.attr_i64("Id").unwrap_or(0);
    let mut user_name = String::new();
    let mut bypassed = false;
    let mut sidechain = None;
    let mut params = BTreeMap::new();
    let mut sample_refs = Vec::new();

    if is_empty {
        return Ok(AlsDevice::Native {
            id,
            tag: tag.to_string(),
            user_name,
            bypassed,
            sidechain,
            params,
            sample_refs,
            extra_xml: None,
        });
    }

    let mut sub_stack: Vec<String> = Vec::new();
    let mut range_min: Option<f64> = None;
    let mut range_max: Option<f64> = None;
    let mut in_key_midi = false;
    let mut km_channel: Option<i32> = None;
    let mut km_cc: Option<i32> = None;

    loop {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if sub_stack.is_empty() {
                    match name.as_str() {
                        "On" => {
                            bypassed = parse_device_on(stream, false, tag, ctx)?;
                            continue;
                        }
                        "SideChain" => {
                            sidechain = Some(parse_sidechain(stream, false, tag, ctx)?);
                            continue;
                        }
                        "SourceContext" | "ViewData" | "LastPresetRef" => {
                            stream.skip_element()?;
                            continue;
                        }
                        "UserName" => {
                            if let Some(v) = attrs.value() {
                                user_name = v.to_string();
                            }
                            stream.skip_element()?;
                            continue;
                        }
                        _ => {}
                    }
                }
                match name.as_str() {
                    "SourceContext" | "ViewData" => {
                        stream.skip_element()?;
                        continue;
                    }
                    "SampleRef" => {
                        if let Some(fr) = parse_sample_ref(stream, false)? {
                            sample_refs.push(fr);
                        }
                        continue;
                    }
                    "FileRef" => {
                        let fr = parse_file_ref(stream, false)?;
                        if !fr.is_empty() {
                            sample_refs.push(fr);
                        }
                        continue;
                    }
                    _ => {}
                }
                handle_native_inner(
                    &sub_stack,
                    &name,
                    &attrs,
                    tag,
                    &mut params,
                    &mut range_min,
                    &mut range_max,
                    &mut in_key_midi,
                    &mut km_channel,
                    &mut km_cc,
                    ctx,
                );
                sub_stack.push(name);
            }
            StreamEvent::Empty { name, attrs } => {
                if sub_stack.is_empty() && name == "UserName" {
                    if let Some(v) = attrs.value() {
                        user_name = v.to_string();
                    }
                    continue;
                }
                handle_native_inner(
                    &sub_stack,
                    &name,
                    &attrs,
                    tag,
                    &mut params,
                    &mut range_min,
                    &mut range_max,
                    &mut in_key_midi,
                    &mut km_channel,
                    &mut km_cc,
                    ctx,
                );
            }
            StreamEvent::End { name } => {
                if sub_stack.is_empty() {
                    break;
                }
                sub_stack.pop();
                if name == "KeyMidi" {
                    if km_channel == Some(16)
                        && let Some(cc) = km_cc.and_then(|c| usize::try_from(c).ok())
                    {
                        let param_path = join_param_path(&sub_stack);
                        if !param_path.is_empty() {
                            ctx.record_macro_mapping(
                                cc,
                                tag,
                                param_path,
                                range_min.unwrap_or(0.0),
                                range_max.unwrap_or(1.0),
                            );
                        }
                    }
                    in_key_midi = false;
                    km_channel = None;
                    km_cc = None;
                } else if sub_stack.is_empty() {
                    range_min = None;
                    range_max = None;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(format!(
                    "unexpected EOF inside native device <{tag}>"
                )));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(AlsDevice::Native {
        id,
        tag: tag.to_string(),
        user_name,
        bypassed,
        sidechain,
        params,
        sample_refs,
        extra_xml: None,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared inner tag processor for Start/Empty events in native devices"
)]
fn handle_native_inner(
    sub_stack: &[String],
    name: &str,
    attrs: &[(String, String)],
    device_tag: &str,
    params: &mut BTreeMap<String, AlsParamValue>,
    range_min: &mut Option<f64>,
    range_max: &mut Option<f64>,
    in_key_midi: &mut bool,
    km_channel: &mut Option<i32>,
    km_cc: &mut Option<i32>,
    ctx: &mut ParseContext,
) {
    match name {
        "Manual" => {
            if let Some(raw) = attrs.value() {
                let param_path = join_param_path(sub_stack);
                if !param_path.is_empty() {
                    params.insert(param_path, parse_param_value(raw));
                }
            }
        }
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                let param_path = join_param_path(sub_stack);
                ctx.record_pointee(
                    pid,
                    name == "ModulationTarget",
                    AlsPointeeKind::NativeDeviceParam {
                        device_path: ctx.device_path.clone(),
                        device_tag: device_tag.to_string(),
                        param_path,
                    },
                );
            }
        }
        "KeyMidi" => {
            *in_key_midi = true;
            *km_channel = None;
            *km_cc = None;
        }
        "Channel" if *in_key_midi => *km_channel = attrs.value_i32(),
        "NoteOrController" if *in_key_midi => *km_cc = attrs.value_i32(),
        "Min"
            if sub_stack
                .last()
                .is_some_and(|p| p == "MidiControllerRange" || p == "MidiCCOnOffThresholds") =>
        {
            *range_min = attrs.value_f64();
        }
        "Max"
            if sub_stack
                .last()
                .is_some_and(|p| p == "MidiControllerRange" || p == "MidiCCOnOffThresholds") =>
        {
            *range_max = attrs.value_f64();
        }
        _ => {
            if !IGNORED_NATIVE_TAGS.contains(&name)
                && !*in_key_midi
                && !sub_stack
                    .last()
                    .is_some_and(|p| p == "MidiControllerRange" || p == "MidiCCOnOffThresholds")
                && let Some(raw) = attrs.value()
                && !raw.is_empty()
            {
                let mut key = join_param_path(sub_stack);
                if !key.is_empty() {
                    key.push('/');
                }
                key.push_str(name);
                params.entry(key).or_insert_with(|| parse_param_value(raw));
            }
        }
    }
}

fn join_param_path(sub_stack: &[String]) -> String {
    let mut parts = Vec::with_capacity(sub_stack.len());
    for seg in sub_stack {
        if !matches!(
            seg.as_str(),
            "ParameterValue" | "Value" | "MidiControllerRange" | "MidiCCOnOffThresholds"
        ) {
            parts.push(seg.as_str());
        }
    }
    parts.join("/")
}

fn parse_param_value(raw: &str) -> AlsParamValue {
    let trimmed = raw.trim();
    match trimmed {
        "true" => AlsParamValue::Bool(true),
        "false" => AlsParamValue::Bool(false),
        _ => {
            if !trimmed.contains('.')
                && !trimmed.contains('e')
                && !trimmed.contains('E')
                && let Ok(i) = trimmed.parse::<i64>()
            {
                return AlsParamValue::Int(i);
            }
            if let Ok(f) = trimmed.parse::<f64>()
                && f.is_finite()
            {
                return AlsParamValue::Float(f);
            }
            AlsParamValue::String(raw.to_string())
        }
    }
}

/// Parses an M4L (`MxDevice*`) or unrecognized device, capturing compact raw XML bytes alongside
/// `user_name`, `bypassed`, `sample_refs`, and M4L `PointeeId`s.
pub(crate) fn parse_unknown_device<R: BufRead>(
    stream: &mut XmlStream<R>,
    tag: &str,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<AlsDevice, AlsError> {
    let id = open_attrs.attr_i64("Id").unwrap_or(0);
    let mut user_name = String::new();
    let mut bypassed = false;
    let mut sample_refs = Vec::new();
    let mut active_fileref: Option<(usize, FileRefBuilder)> = None;
    let mut active_mxd_param_name: Option<String> = None;

    let raw_xml = stream.capture_element_xml(tag, open_attrs, is_empty, |stack, ev| {
        let depth = stack.len();
        match ev {
            StreamEvent::Start { name, attrs } | StreamEvent::Empty { name, attrs } => {
                if depth == 2 && name == "UserName" {
                    if let Some(v) = attrs.value() {
                        user_name = v.to_string();
                    }
                } else if depth == 3
                    && stack.get(1).map(String::as_str) == Some("On")
                    && name == "Manual"
                {
                    if let Some(v) = attrs.value_bool() {
                        bypassed = !v;
                    }
                } else if depth == 3
                    && stack.get(1).map(String::as_str) == Some("On")
                    && matches!(name.as_str(), "AutomationTarget" | "ModulationTarget")
                {
                    if let Some(pid) = attrs.attr_u64("Id") {
                        ctx.record_pointee(
                            pid,
                            name == "ModulationTarget",
                            AlsPointeeKind::DeviceBypass {
                                device_path: ctx.device_path.clone(),
                            },
                        );
                    }
                } else if matches!(name.as_str(), "AutomationTarget" | "ModulationTarget") {
                    if let Some(pid) = attrs.attr_u64("Id") {
                        let pname = active_mxd_param_name.clone().unwrap_or_else(|| {
                            stack
                                .iter()
                                .skip(1)
                                .take(stack.len().saturating_sub(2))
                                .map(String::as_str)
                                .collect::<Vec<_>>()
                                .join("/")
                        });
                        ctx.record_pointee(
                            pid,
                            name == "ModulationTarget",
                            AlsPointeeKind::M4lParam {
                                device_path: ctx.device_path.clone(),
                                device_tag: tag.to_string(),
                                param_name: pname,
                            },
                        );
                    }
                } else if name == "Name"
                    && stack.iter().any(|s| {
                        matches!(
                            s.as_str(),
                            "MxDFloatParameter" | "MxDIntParameter" | "MxDBoolParameter"
                        )
                    })
                    && let Some(v) = attrs.value()
                    && !v.is_empty()
                {
                    active_mxd_param_name = Some(v.to_string());
                }

                if !stack.iter().any(|s| s == "SourceContext") {
                    if name == "FileRef" && active_fileref.is_none() {
                        active_fileref = Some((depth, FileRefBuilder::default()));
                    } else if let Some((fr_depth, ref mut builder)) = active_fileref {
                        if depth == fr_depth + 1 {
                            builder.feed_child(name, attrs.value());
                        } else if depth == fr_depth + 2
                            && name == "RelativePathElement"
                            && stack.get(fr_depth).map(String::as_str) == Some("RelativePath")
                        {
                            builder.push_relative_dir(
                                attrs.attr("Dir").unwrap_or_default().to_string(),
                            );
                        }
                    }
                }
            }
            StreamEvent::End { name } => {
                if let Some((fr_depth, _)) = active_fileref
                    && depth == fr_depth
                    && name == "FileRef"
                    && let Some((_, builder)) = active_fileref.take()
                {
                    let fr = builder.build();
                    if !fr.is_empty() {
                        sample_refs.push(fr);
                    }
                }
                if matches!(
                    name.as_str(),
                    "MxDFloatParameter" | "MxDIntParameter" | "MxDBoolParameter"
                ) {
                    active_mxd_param_name = None;
                }
            }
            _ => {}
        }
    })?;

    Ok(AlsDevice::Unknown {
        id,
        tag: tag.to_string(),
        user_name,
        bypassed,
        sample_refs,
        raw_xml,
    })
}
