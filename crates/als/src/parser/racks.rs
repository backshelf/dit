//! Streaming recursive parser for Ableton Racks (`*GroupDevice`), macros (16 in Live 12, up to
//! 64 in Live 13), chain selector, and macro variation snapshots.
//!
//! Owns [`parse_rack`]; delegates branch/pad/chain-mixer parsing to [`crate::parser::rack_chains`].

use std::collections::BTreeMap;
use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::{AlsDevice, AlsMacroVariation, AlsPointeeKind, AlsRackKind, AlsRackMacro};
use crate::parser::devices::parse_device_on;
use crate::parser::rack_chains::parse_branches_container;
use crate::parser::stream::{
    AttrsExt, MAX_RACK_DEPTH, ParseContext, RackMacroFrame, StreamEvent, XmlStream,
};

/// Parses an already-opened `*GroupDevice` rack element recursively.
pub(crate) fn parse_rack<R: BufRead>(
    stream: &mut XmlStream<R>,
    kind: AlsRackKind,
    open_attrs: &[(String, String)],
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<AlsDevice, AlsError> {
    let id = open_attrs.attr_i64("Id").unwrap_or(0);
    if is_empty {
        return Ok(AlsDevice::Rack {
            id,
            kind,
            user_name: String::new(),
            bypassed: false,
            chains: Vec::new(),
            return_chains: Vec::new(),
            macros: Vec::new(),
            macro_mappings: Vec::new(),
            variations: Vec::new(),
            chain_selector: 0.0,
            visible_macros: 8,
        });
    }
    if ctx.rack_stack.len() >= MAX_RACK_DEPTH {
        stream.skip_element()?;
        return Err(AlsError::Malformed(format!(
            "rack nesting exceeded maximum depth of {MAX_RACK_DEPTH}"
        )));
    }

    let rack_tag = kind.xml_tag();
    let mut user_name = String::new();
    let mut bypassed = false;
    let mut chains = Vec::new();
    let mut return_chains = Vec::new();
    let mut macro_values: BTreeMap<usize, f64> = BTreeMap::new();
    let mut macro_names: BTreeMap<usize, String> = BTreeMap::new();
    let mut macro_defaults: BTreeMap<usize, f64> = BTreeMap::new();
    let mut variations = Vec::new();
    let mut chain_selector = 0.0_f64;
    let mut visible_macros: usize = 8;

    ctx.rack_stack.push(RackMacroFrame {
        base_path_len: ctx.device_path.len(),
        mappings: Vec::new(),
    });

    let mut depth: usize = 1;
    let parse_res: Result<(), AlsError> = (|| {
        while depth > 0 {
            match stream.next_event()? {
                StreamEvent::Start { name, attrs } => {
                    if depth == 1 {
                        if let Some(idx) = parse_indexed_tag(&name, "MacroControls.") {
                            let val = parse_macro_control(stream, idx, false, ctx)?;
                            macro_values.insert(idx, val);
                            continue;
                        }
                        match name.as_str() {
                            "On" => {
                                bypassed = parse_device_on(stream, false, rack_tag, ctx)?;
                                continue;
                            }
                            "MacroControls" => {
                                parse_macro_controls_container(stream, &mut macro_values, ctx)?;
                                continue;
                            }
                            "MacroVariations" => {
                                variations = parse_macro_variations(stream)?;
                                continue;
                            }
                            "ChainSelector" => {
                                chain_selector = parse_chain_selector(stream, ctx)?;
                                continue;
                            }
                            "Branches" => {
                                chains = parse_branches_container(stream, false, ctx)?;
                                continue;
                            }
                            "ReturnBranches" => {
                                return_chains = parse_branches_container(stream, true, ctx)?;
                                continue;
                            }
                            "SourceContext" | "ViewData" | "LastPresetRef" => {
                                stream.skip_element()?;
                                continue;
                            }
                            _ => {
                                apply_rack_scalar(
                                    &name,
                                    &attrs,
                                    &mut user_name,
                                    &mut visible_macros,
                                    &mut macro_names,
                                    &mut macro_defaults,
                                );
                                depth += 1;
                            }
                        }
                    } else {
                        depth += 1;
                    }
                }
                StreamEvent::Empty { name, attrs } => {
                    if depth == 1 {
                        if let Some(idx) = parse_indexed_tag(&name, "MacroControls.") {
                            let val = parse_macro_control(stream, idx, true, ctx)?;
                            macro_values.insert(idx, val);
                        } else {
                            apply_rack_scalar(
                                &name,
                                &attrs,
                                &mut user_name,
                                &mut visible_macros,
                                &mut macro_names,
                                &mut macro_defaults,
                            );
                        }
                    }
                }
                StreamEvent::End { .. } => depth -= 1,
                StreamEvent::Eof => {
                    return Err(AlsError::Malformed(format!(
                        "unexpected EOF inside <{rack_tag}>"
                    )));
                }
                StreamEvent::Text(_) => {}
            }
        }
        Ok(())
    })();

    let macro_mappings = ctx
        .rack_stack
        .pop()
        .map(|frame| frame.mappings)
        .unwrap_or_default();
    parse_res?;

    let mut macros = Vec::with_capacity(macro_values.len());
    for (idx, value) in macro_values {
        let name = macro_names
            .remove(&idx)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Macro {}", idx + 1));
        macros.push(AlsRackMacro {
            index: idx,
            name,
            value,
            default_value: macro_defaults.get(&idx).copied(),
        });
    }

    Ok(AlsDevice::Rack {
        id,
        kind,
        user_name,
        bypassed,
        chains,
        return_chains,
        macros,
        macro_mappings,
        variations,
        chain_selector,
        visible_macros,
    })
}

fn apply_rack_scalar(
    tag: &str,
    attrs: &[(String, String)],
    user_name: &mut String,
    visible_macros: &mut usize,
    macro_names: &mut BTreeMap<usize, String>,
    macro_defaults: &mut BTreeMap<usize, f64>,
) {
    if tag == "UserName" {
        if let Some(v) = attrs.value() {
            *user_name = v.to_string();
        }
    } else if tag == "NumVisibleMacroControls" {
        if let Some(v) = attrs.value_u32().and_then(|n| usize::try_from(n).ok()) {
            *visible_macros = v;
        }
    } else if let Some(idx) = parse_indexed_tag(tag, "MacroDisplayNames.") {
        if let Some(v) = attrs.value() {
            macro_names.insert(idx, v.to_string());
        }
    } else if let Some(idx) = parse_indexed_tag(tag, "MacroDefaults.")
        && let Some(v) = attrs.value_f64()
    {
        macro_defaults.insert(idx, v);
    }
}

fn parse_indexed_tag(tag: &str, prefix: &str) -> Option<usize> {
    tag.strip_prefix(prefix)?.parse::<usize>().ok()
}

/// Parses Live 13's `<MacroControls>` wrapper containing `<MacroControls.0>`..`<MacroControls.63>`.
fn parse_macro_controls_container<R: BufRead>(
    stream: &mut XmlStream<R>,
    macro_values: &mut BTreeMap<usize, f64>,
    ctx: &mut ParseContext,
) -> Result<(), AlsError> {
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1
                    && let Some(idx) = parse_indexed_tag(&name, "MacroControls.")
                {
                    let val = parse_macro_control(stream, idx, false, ctx)?;
                    macro_values.insert(idx, val);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { name, .. } => {
                if depth == 1
                    && let Some(idx) = parse_indexed_tag(&name, "MacroControls.")
                {
                    let val = parse_macro_control(stream, idx, true, ctx)?;
                    macro_values.insert(idx, val);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MacroControls>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(())
}

fn parse_macro_control<R: BufRead>(
    stream: &mut XmlStream<R>,
    macro_index: usize,
    is_empty: bool,
    ctx: &mut ParseContext,
) -> Result<f64, AlsError> {
    if is_empty {
        return Ok(0.0);
    }
    let mut value = 0.0_f64;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    handle_macro_control_child(&name, &attrs, macro_index, &mut value, ctx);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    handle_macro_control_child(&name, &attrs, macro_index, &mut value, ctx);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MacroControls.N>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(value)
}

fn handle_macro_control_child(
    tag: &str,
    attrs: &[(String, String)],
    macro_index: usize,
    value: &mut f64,
    ctx: &mut ParseContext,
) {
    match tag {
        "Manual" => {
            if let Some(v) = attrs.value_f64() {
                *value = v;
            }
        }
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    pid,
                    tag == "ModulationTarget",
                    AlsPointeeKind::RackMacro {
                        device_path: ctx.device_path.clone(),
                        macro_index,
                    },
                );
            }
        }
        _ => {}
    }
}

fn parse_chain_selector<R: BufRead>(
    stream: &mut XmlStream<R>,
    ctx: &mut ParseContext,
) -> Result<f64, AlsError> {
    let mut value = 0.0_f64;
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    handle_chain_selector_child(&name, &attrs, &mut value, ctx);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    handle_chain_selector_child(&name, &attrs, &mut value, ctx);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <ChainSelector>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(value)
}

fn handle_chain_selector_child(
    tag: &str,
    attrs: &[(String, String)],
    value: &mut f64,
    ctx: &mut ParseContext,
) {
    match tag {
        "Manual" => {
            if let Some(v) = attrs.value_f64() {
                *value = v;
            }
        }
        "AutomationTarget" | "ModulationTarget" => {
            if let Some(pid) = attrs.attr_u64("Id") {
                ctx.record_pointee(
                    pid,
                    tag == "ModulationTarget",
                    AlsPointeeKind::RackChainSelector {
                        device_path: ctx.device_path.clone(),
                    },
                );
            }
        }
        _ => {}
    }
}

fn parse_macro_variations<R: BufRead>(
    stream: &mut XmlStream<R>,
) -> Result<Vec<AlsMacroVariation>, AlsError> {
    let mut variations = Vec::new();
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if name == "MacroSnapshot" {
                    variations.push(parse_macro_snapshot(stream, &attrs)?);
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MacroVariations>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(variations)
}

fn parse_macro_snapshot<R: BufRead>(
    stream: &mut XmlStream<R>,
    open_attrs: &[(String, String)],
) -> Result<AlsMacroVariation, AlsError> {
    let id = open_attrs.attr_i64("Id").unwrap_or(0);
    let mut snapshot_name = String::new();
    let mut vals: BTreeMap<usize, f64> = BTreeMap::new();
    let mut depth: usize = 1;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_snapshot_field(&name, &attrs, &mut snapshot_name, &mut vals);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_snapshot_field(&name, &attrs, &mut snapshot_name, &mut vals);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <MacroSnapshot>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    let max_idx = vals.keys().next_back().copied();
    let mut values = match max_idx {
        Some(m) => vec![0.0; m + 1],
        None => Vec::new(),
    };
    for (idx, v) in vals {
        if let Some(slot) = values.get_mut(idx) {
            *slot = v;
        }
    }

    Ok(AlsMacroVariation {
        id,
        name: snapshot_name,
        values,
    })
}

fn apply_snapshot_field(
    tag: &str,
    attrs: &[(String, String)],
    snapshot_name: &mut String,
    vals: &mut BTreeMap<usize, f64>,
) {
    if tag == "SnapshotName" {
        if let Some(v) = attrs.value() {
            *snapshot_name = v.to_string();
        }
    } else if let Some(idx) = parse_indexed_tag(tag, "MacroValues.")
        && let Some(v) = attrs.value_f64()
    {
        vals.insert(idx, v);
    }
}
