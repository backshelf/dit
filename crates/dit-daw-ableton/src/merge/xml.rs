//! Exact byte-span XML scanner and constants for surgical Ableton Live edits.
//!
//! Only operates on `LeafKind::Text` leaves; `LeafKind::Blob` leaves (`ProcessorState`,
//! `ControllerState`, `Buffer`) are never scanned or modified.

use std::sync::LazyLock;

use dit_core::DawError;
use regex::Regex;

pub(crate) const TRACK_TAGS: [&str; 4] = ["AudioTrack", "MidiTrack", "ReturnTrack", "GroupTrack"];
pub(crate) const SECTION_TRACK_TAGS: [&str; 3] = ["MainTrack", "MasterTrack", "PreHearTrack"];
pub(crate) const ROUTING_PARENT_TAGS: [&str; 5] = [
    "AudioOutputRouting",
    "AudioInputRouting",
    "MidiOutputRouting",
    "MidiInputRouting",
    "Routable",
];
pub(crate) const BLOB_TAGS: [&str; 3] = ["Buffer", "ProcessorState", "ControllerState"];

/// Returns `true` for every Ableton Live element whose `Id` attribute allocates from the
/// document-wide `<LiveSet><NextPointeeId>` sequence:
/// - `<Pointee Id="...">`
/// - `<AutomationTarget Id="...">` (and any `*AutomationTarget`)
/// - `<ModulationTarget Id="...">` and sequencer modulation targets such as
///   `<VolumeModulationTarget>`, `<TranspositionModulationTarget>`,
///   `<TransientEnvelopeModulationTarget>`, `<GrainSizeModulationTarget>`,
///   `<FluxModulationTarget>`, `<SampleOffsetModulationTarget>`,
///   `<ComplexProFormantsModulationTarget>`, and `<ComplexProEnvelopeModulationTarget>`
/// - `<ControllerTargets.0 Id="...">` .. `<ControllerTargets.130 Id="...">` under
///   `<MidiControllers>` on MIDI tracks
pub(crate) fn is_pointee_def_tag(name: &str) -> bool {
    name == "Pointee"
        || name.ends_with("AutomationTarget")
        || name.ends_with("ModulationTarget")
        || name.starts_with("ControllerTargets.")
}

/// Matches Ableton cross-track routing targets such as:
///   `AudioOut/Track.14`
///   `AudioOut/Track.14/TrackIn`
///   `AudioIn/Track.14/PostMixer`
///   `MidiOut/Track.16/TrackIn`
///   `MidiIn/Track.15`
pub(crate) static ROUTING_TRACK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(AudioOut|AudioIn|MidiOut|MidiIn)/Track\.([0-9]+)((?:[/.].*)?)$")
        .expect("routing track regex is valid")
});

#[derive(Debug, Clone)]
pub(crate) struct AttrSpan {
    pub(crate) key: String,
    pub(crate) val_start: usize,
    pub(crate) val_end: usize,
    pub(crate) value: String,
}

#[derive(Debug)]
pub(crate) enum ScanEvent {
    Open {
        name: String,
        attrs: Vec<AttrSpan>,
        self_closing: bool,
        start: usize,
        end: usize,
    },
    Close {
        name: String,
        start: usize,
        end: usize,
    },
}

const DELIMITED: [(&[u8], &[u8]); 3] = [(b"<!--", b"-->"), (b"<![CDATA[", b"]]>"), (b"<?", b"?>")];

/// Walks `xml` bytes, invoking `on_event` for every open, self-closing, and close tag while
/// skipping comments, CDATA sections, processing instructions, and declarations. Every tag and
/// attribute span carries exact byte offsets inside `xml` so callers can apply surgical
/// byte-slice replacements without re-serializing XML or altering unrelated whitespace.
pub(crate) fn scan_xml_tags(
    xml: &[u8],
    mut on_event: impl FnMut(ScanEvent) -> Result<(), DawError>,
) -> Result<(), DawError> {
    let mut pos = 0;
    while let Some(rel) = xml[pos..].iter().position(|&b| b == b'<') {
        let start = pos + rel;
        let rest = &xml[start..];

        let mut handled_delimited = false;
        for (open, close) in DELIMITED {
            if rest.starts_with(open) {
                let end = find_bytes(xml, close, start + open.len()).ok_or_else(|| {
                    DawError::Malformed(format!("unterminated markup at byte {start}"))
                })?;
                pos = end + close.len();
                handled_delimited = true;
                break;
            }
        }
        if handled_delimited {
            continue;
        }

        let end = find_tag_end(xml, start)?;
        let inner = &xml[start + 1..end - 1];
        if inner.starts_with(b"!") {
            pos = end;
            continue;
        }

        if let Some(close_name) = inner.strip_prefix(b"/") {
            let name = std::str::from_utf8(close_name.trim_ascii_end())
                .map_err(|e| DawError::Malformed(format!("invalid utf-8 in closing tag: {e}")))?
                .to_owned();
            on_event(ScanEvent::Close { name, start, end })?;
            pos = end;
            continue;
        }

        let (body, self_closing) = match inner.strip_suffix(b"/") {
            Some(trimmed) => (trimmed, true),
            None => (inner, false),
        };
        let name_len = body
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(body.len());
        let name = std::str::from_utf8(&body[..name_len])
            .map_err(|e| DawError::Malformed(format!("invalid utf-8 in tag name: {e}")))?
            .to_owned();
        let attrs_offset = start + 1 + name_len;
        let attrs = parse_attr_spans(&body[name_len..], attrs_offset)?;
        on_event(ScanEvent::Open {
            name,
            attrs,
            self_closing,
            start,
            end,
        })?;
        pos = end;
    }
    Ok(())
}

pub(crate) fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|off| from + off)
}

fn find_tag_end(doc: &[u8], start: usize) -> Result<usize, DawError> {
    let mut quote = None;
    for (i, &b) in doc.iter().enumerate().skip(start + 1) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Ok(i + 1),
            None => {}
        }
    }
    Err(DawError::Malformed(format!(
        "unterminated tag at byte {start}"
    )))
}

fn parse_attr_spans(attrs: &[u8], base_offset: usize) -> Result<Vec<AttrSpan>, DawError> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < attrs.len() {
        while i < attrs.len() && attrs[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= attrs.len() {
            break;
        }
        let key_start = i;
        while i < attrs.len() && attrs[i] != b'=' && !attrs[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_end = i;
        while i < attrs.len() && attrs[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= attrs.len() || attrs[i] != b'=' {
            break;
        }
        i += 1;
        while i < attrs.len() && attrs[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= attrs.len() || (attrs[i] != b'"' && attrs[i] != b'\'') {
            break;
        }
        let quote = attrs[i];
        i += 1;
        let val_start = i;
        while i < attrs.len() && attrs[i] != quote {
            i += 1;
        }
        let val_end = i;
        if i < attrs.len() {
            i += 1;
        }
        let key = std::str::from_utf8(&attrs[key_start..key_end])
            .map_err(|e| DawError::Malformed(format!("invalid utf-8 in attribute key: {e}")))?
            .to_owned();
        let value = std::str::from_utf8(&attrs[val_start..val_end])
            .map_err(|e| DawError::Malformed(format!("invalid utf-8 in attribute value: {e}")))?
            .to_owned();
        out.push(AttrSpan {
            key,
            val_start: base_offset + val_start,
            val_end: base_offset + val_end,
            value,
        });
    }
    Ok(out)
}

pub(crate) fn attr_span<'a>(attrs: &'a [AttrSpan], key: &str) -> Option<&'a AttrSpan> {
    attrs.iter().find(|a| a.key == key)
}

pub(crate) fn apply_edits(
    src: &[u8],
    edits: &mut [(usize, usize, String)],
) -> Result<Vec<u8>, DawError> {
    if edits.is_empty() {
        return Ok(src.to_vec());
    }
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = Vec::with_capacity(src.len() + 64);
    let mut cursor = 0;
    for (start, end, replacement) in edits.iter() {
        if *start < cursor || *end > src.len() || *start > *end {
            return Err(DawError::Malformed(format!(
                "invalid or overlapping edit range {start}..{end} (cursor {cursor})"
            )));
        }
        out.extend_from_slice(&src[cursor..*start]);
        out.extend_from_slice(replacement.as_bytes());
        cursor = *end;
    }
    out.extend_from_slice(&src[cursor..]);
    Ok(out)
}
