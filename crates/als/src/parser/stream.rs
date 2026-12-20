//! Core streaming XML reader wrapper and shared parser context for `.als` decoding.
//!
//! Owns [`XmlStream`] (zero-DOM event reader with reusable byte buffer), [`ParseContext`]
//! (tracks live version, active track/device path, `PointeeId` recorder, and enclosing rack
//! macro-mapping collector), and small shared sub-parsers (`ScaleInformation`, routing, zones).

use std::collections::HashMap;
use std::io::BufRead;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::error::AlsError;
use crate::ir::{
    AlsDevicePathSegment, AlsMacroMapping, AlsPointeeKind, AlsPointeeTarget, AlsRouting,
    AlsScaleInfo, AlsZoneRange,
};
use crate::schema::{decode_root_note, scale_name_from_index};
use crate::xml::{Tag, decode_entities};

/// Maximum nested rack depth permitted to guard against pathological/cyclic XML.
pub(crate) const MAX_RACK_DEPTH: usize = 32;

/// Owned XML token produced by [`XmlStream::next_event`].
#[derive(Debug)]
pub(crate) enum StreamEvent {
    Start {
        name: String,
        attrs: Vec<(String, String)>,
    },
    Empty {
        name: String,
        attrs: Vec<(String, String)>,
    },
    End {
        name: String,
    },
    Text(String),
    Eof,
}

/// Attribute helper methods over parsed `(key, decoded_value)` pairs.
pub(crate) trait AttrsExt {
    fn attr(&self, key: &str) -> Option<&str>;
    fn value(&self) -> Option<&str> {
        self.attr("Value")
    }
    fn value_f64(&self) -> Option<f64> {
        self.attr_f64("Value")
    }
    fn value_i64(&self) -> Option<i64> {
        self.attr_i64("Value")
    }
    fn value_i32(&self) -> Option<i32> {
        self.attr_i32("Value")
    }
    fn value_u64(&self) -> Option<u64> {
        self.attr_u64("Value")
    }
    fn value_u32(&self) -> Option<u32> {
        self.attr_u32("Value")
    }
    fn value_bool(&self) -> Option<bool> {
        self.attr_bool("Value")
    }
    fn attr_f64(&self, key: &str) -> Option<f64> {
        self.attr(key)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    }
    fn attr_i64(&self, key: &str) -> Option<i64> {
        self.attr(key)?.trim().parse::<i64>().ok()
    }
    fn attr_i32(&self, key: &str) -> Option<i32> {
        self.attr(key)?.trim().parse::<i32>().ok()
    }
    fn attr_u64(&self, key: &str) -> Option<u64> {
        self.attr(key)?.trim().parse::<u64>().ok()
    }
    fn attr_u32(&self, key: &str) -> Option<u32> {
        self.attr(key)?.trim().parse::<u32>().ok()
    }
    fn attr_bool(&self, key: &str) -> Option<bool> {
        match self.attr(key)?.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }
}

impl AttrsExt for [(String, String)] {
    fn attr(&self, key: &str) -> Option<&str> {
        self.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// Zero-DOM streaming wrapper around [`quick_xml::Reader`] with a single reusable buffer.
pub(crate) struct XmlStream<R: BufRead> {
    reader: Reader<R>,
    buf: Vec<u8>,
}

impl<R: BufRead> XmlStream<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader: Reader::from_reader(reader),
            buf: Vec::with_capacity(16 * 1024),
        }
    }

    /// Reads the next significant XML event (skipping comments, PIs, decls, and whitespace-only text
    /// when not needed by callers — note text is returned verbatim when non-empty).
    pub(crate) fn next_event(&mut self) -> Result<StreamEvent, AlsError> {
        loop {
            self.buf.clear();
            match self
                .reader
                .read_event_into(&mut self.buf)
                .map_err(|e| AlsError::Malformed(e.to_string()))?
            {
                Event::Start(e) => {
                    return Ok(StreamEvent::Start {
                        name: e.name().as_ref().to_string(),
                        attrs: extract_attrs(&e),
                    });
                }
                Event::Empty(e) => {
                    return Ok(StreamEvent::Empty {
                        name: e.name().as_ref().to_string(),
                        attrs: extract_attrs(&e),
                    });
                }
                Event::End(e) => {
                    return Ok(StreamEvent::End {
                        name: e.name().as_ref().to_string(),
                    });
                }
                Event::Text(t) => {
                    let s = t.as_ref();
                    if !s.is_empty() {
                        return Ok(StreamEvent::Text(s.to_string()));
                    }
                }
                Event::CData(c) => {
                    let s = c.as_ref();
                    if !s.is_empty() {
                        return Ok(StreamEvent::Text(s.to_string()));
                    }
                }
                Event::Eof => return Ok(StreamEvent::Eof),
                _ => {}
            }
        }
    }

    /// Fast-forwards past the remainder of an already-opened `Start` element in O(1) memory,
    /// without allocating attribute strings.
    pub(crate) fn skip_element(&mut self) -> Result<(), AlsError> {
        let mut depth: usize = 1;
        while depth > 0 {
            self.buf.clear();
            match self
                .reader
                .read_event_into(&mut self.buf)
                .map_err(|e| AlsError::Malformed(e.to_string()))?
            {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                Event::Eof => {
                    return Err(AlsError::Malformed(
                        "unexpected EOF while skipping XML element".to_string(),
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Captures an already-opened element and all its descendants as compact UTF-8 XML bytes,
    /// while optionally inspecting `<FileRef>` / `<AutomationTarget>` / `<UserName>` / `<On>`
    /// via a callback hook.
    pub(crate) fn capture_element_xml<F>(
        &mut self,
        open_tag: &str,
        open_attrs: &[(String, String)],
        is_empty: bool,
        mut on_event: F,
    ) -> Result<Vec<u8>, AlsError>
    where
        F: FnMut(&[String], &StreamEvent),
    {
        let mut out = Vec::with_capacity(512);
        write_open_tag(&mut out, open_tag, open_attrs, is_empty);
        if is_empty {
            return Ok(out);
        }

        let mut stack = vec![open_tag.to_string()];
        while !stack.is_empty() {
            let ev = self.next_event()?;
            match &ev {
                StreamEvent::Start { name, attrs } => {
                    write_open_tag(&mut out, name, attrs, false);
                    stack.push(name.clone());
                    on_event(&stack, &ev);
                }
                StreamEvent::Empty { name, attrs } => {
                    write_open_tag(&mut out, name, attrs, true);
                    stack.push(name.clone());
                    on_event(&stack, &ev);
                    stack.pop();
                }
                StreamEvent::End { name } => {
                    on_event(&stack, &ev);
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(name.as_bytes());
                    out.push(b'>');
                    stack.pop();
                }
                StreamEvent::Text(text) => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        on_event(&stack, &ev);
                        write_escaped_text(&mut out, trimmed);
                    }
                }
                StreamEvent::Eof => {
                    return Err(AlsError::Malformed(format!(
                        "unexpected EOF inside <{open_tag}>"
                    )));
                }
            }
        }
        Ok(out)
    }
}

fn extract_attrs(e: &BytesStart<'_>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for attr in e.attributes().filter_map(Result::ok) {
        let key = attr.key.as_ref().to_string();
        let val = decode_entities(&attr.value).into_owned();
        out.push((key, val));
    }
    out
}

fn write_open_tag(out: &mut Vec<u8>, name: &str, attrs: &[(String, String)], is_empty: bool) {
    out.push(b'<');
    out.extend_from_slice(name.as_bytes());
    for (k, v) in attrs {
        out.push(b' ');
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b"=\"");
        write_escaped_attr(out, v);
        out.push(b'"');
    }
    if is_empty {
        out.extend_from_slice(b"/>");
    } else {
        out.push(b'>');
    }
}

fn write_escaped_attr(out: &mut Vec<u8>, value: &str) {
    for b in value.bytes() {
        match b {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            _ => out.push(b),
        }
    }
}

fn write_escaped_text(out: &mut Vec<u8>, value: &str) {
    for b in value.bytes() {
        match b {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            _ => out.push(b),
        }
    }
}

/// Active rack macro collector frame pushed onto [`ParseContext::rack_stack`].
#[derive(Debug)]
pub(crate) struct RackMacroFrame {
    /// Length of `ParseContext::device_path` at the rack itself (relative paths slice after this).
    pub(crate) base_path_len: usize,
    /// Collected macro mappings targeting parameters inside this rack.
    pub(crate) mappings: Vec<AlsMacroMapping>,
}

/// Mutable cross-cutting context threaded through the streaming `.als` parser.
#[derive(Debug, Default)]
pub(crate) struct ParseContext {
    /// Parsed Ableton Live major version (e.g. `10`, `11`, `12`, `13`).
    pub(crate) live_major: Option<u32>,
    /// Currently open track XML `Id` (`None` outside a track or on MasterTrack without Id).
    pub(crate) current_track_id: Option<i64>,
    /// Currently open track display name (for dropped session clip reports).
    pub(crate) current_track_name: String,
    /// `true` while parsing `<MasterTrack>` or `<MainTrack>`.
    pub(crate) in_master: bool,
    /// Current path from the owning track's device chain to the active device/chain.
    pub(crate) device_path: Vec<AlsDevicePathSegment>,
    /// Enclosing racks collecting `<KeyMidi Channel="16">` macro mappings.
    pub(crate) rack_stack: Vec<RackMacroFrame>,
    /// Recorded `PointeeId -> AlsPointeeTarget` entries gathered during streaming Pass 1.
    pub(crate) pointee_table: HashMap<u64, AlsPointeeTarget>,
}

impl ParseContext {
    /// Records an `<AutomationTarget Id="N">` or `<ModulationTarget Id="N">` in `pointee_table`.
    pub(crate) fn record_pointee(&mut self, id: u64, is_modulation: bool, kind: AlsPointeeKind) {
        self.pointee_table.insert(
            id,
            AlsPointeeTarget {
                track_id: self.current_track_id,
                is_master: self.in_master,
                is_modulation,
                kind,
            },
        );
    }

    /// Records a macro mapping onto the nearest enclosing rack frame, if inside a rack.
    pub(crate) fn record_macro_mapping(
        &mut self,
        macro_index: usize,
        device_tag: &str,
        param: String,
        min: f64,
        max: f64,
    ) {
        if let Some(frame) = self.rack_stack.last_mut() {
            let rel_path = if self.device_path.len() >= frame.base_path_len {
                self.device_path[frame.base_path_len..].to_vec()
            } else {
                Vec::new()
            };
            frame.mappings.push(AlsMacroMapping {
                macro_index,
                target_device_path: rel_path,
                target_device_tag: device_tag.to_string(),
                target_param: param,
                min,
                max,
            });
        }
    }
}

/// Parses a `<ScaleInformation>` block (handling Live 10–11 `RootNote`+named `Name` and
/// Live 12–13 `Root`+numeric `Name` index).
pub(crate) fn parse_scale_info<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<Option<AlsScaleInfo>, AlsError> {
    if is_empty {
        return Ok(None);
    }
    let mut root: Option<u8> = None;
    let mut raw_name: Option<String> = None;
    let mut depth: usize = 1;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_scale_field(&name, &attrs, &mut root, &mut raw_name);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_scale_field(&name, &attrs, &mut root, &mut raw_name);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <ScaleInformation>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    let Some(root_idx) = root else {
        return Ok(None);
    };
    let root_name = decode_root_note(u32::from(root_idx))
        .unwrap_or("C")
        .to_string();
    let (name, name_index) = match raw_name.as_deref() {
        Some(s) if !s.is_empty() => {
            if let Ok(idx) = s.parse::<u32>() {
                let decoded = scale_name_from_index(idx)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Scale {idx}"));
                (decoded, Some(idx))
            } else {
                (s.to_string(), None)
            }
        }
        _ => (String::new(), None),
    };

    Ok(Some(AlsScaleInfo {
        root: root_idx,
        root_name,
        name,
        name_index,
    }))
}

fn apply_scale_field(
    tag: &str,
    attrs: &[(String, String)],
    root: &mut Option<u8>,
    raw_name: &mut Option<String>,
) {
    match tag {
        "Root" | "RootNote" => {
            if let Some(v) = attrs.value_u32().and_then(|n| u8::try_from(n).ok())
                && v < 12
            {
                *root = Some(v);
            }
        }
        "Name" => {
            if let Some(v) = attrs.value() {
                *raw_name = Some(v.to_string());
            }
        }
        _ => {}
    }
}

/// Parses an `<AudioInputRouting>`, `<AudioOutputRouting>`, `<MidiInputRouting>`, or
/// `<MidiOutputRouting>` element.
pub(crate) fn parse_routing<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<AlsRouting, AlsError> {
    let mut routing = AlsRouting::default();
    if is_empty {
        return Ok(routing);
    }
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_routing_field(&name, &attrs, &mut routing);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_routing_field(&name, &attrs, &mut routing);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside routing element".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(routing)
}

fn apply_routing_field(tag: &str, attrs: &[(String, String)], out: &mut AlsRouting) {
    let Some(val) = attrs.value() else {
        return;
    };
    match tag {
        "Target" => out.target = val.to_string(),
        "UpperDisplayString" => out.upper_display = val.to_string(),
        "LowerDisplayString" => out.lower_display = val.to_string(),
        _ => {}
    }
}

/// Parses a `<BranchSelectorRange>`, `<KeyRange>`, or `<VelocityRange>` element.
pub(crate) fn parse_zone_range<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<AlsZoneRange, AlsError> {
    let mut zone = AlsZoneRange::default();
    if is_empty {
        return Ok(zone);
    }
    let mut depth: usize = 1;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    apply_zone_field(&name, &attrs, &mut zone);
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    apply_zone_field(&name, &attrs, &mut zone);
                }
            }
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside zone range".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }
    Ok(zone)
}

fn apply_zone_field(tag: &str, attrs: &[(String, String)], zone: &mut AlsZoneRange) {
    let Some(v) = attrs.value_i32() else {
        return;
    };
    match tag {
        "Min" => zone.min = v,
        "Max" => zone.max = v,
        "CrossfadeMin" => zone.crossfade_min = v,
        "CrossfadeMax" => zone.crossfade_max = v,
        _ => {}
    }
}

/// Helper for `dit-daw-ableton` visitors using [`Tag`].
#[allow(dead_code)]
pub(crate) fn tag_value(tag: &Tag<'_>) -> Option<String> {
    tag.value()
}
