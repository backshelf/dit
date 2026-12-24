//! Exact byte-span XML scanner and constants for surgical Ableton Live edits.
//!
//! Only operates on `LeafKind::Text` leaves; `LeafKind::Blob` leaves (`ProcessorState`,
//! `ControllerState`, `Buffer`) are never scanned or modified.

use std::sync::LazyLock;

use dit_core::DawError;
use regex::Regex;

use crate::xml_scan::{BLOB_TAGS, Markup, iter_attrs, read_markup};

pub(crate) const TRACK_TAGS: [&str; 4] = ["AudioTrack", "MidiTrack", "ReturnTrack", "GroupTrack"];
pub(crate) const SECTION_TRACK_TAGS: [&str; 3] = ["MainTrack", "MasterTrack", "PreHearTrack"];
pub(crate) const ROUTING_PARENT_TAGS: [&str; 5] = [
    "AudioOutputRouting",
    "AudioInputRouting",
    "MidiOutputRouting",
    "MidiInputRouting",
    "Routable",
];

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
        let (markup, end) = read_markup(xml, start)?;
        match markup {
            Markup::Open {
                name,
                attrs,
                self_closing,
            } => {
                let attrs_offset = start + 1 + name.len();
                let name = std::str::from_utf8(name)
                    .map_err(|e| DawError::Malformed(format!("invalid utf-8 in tag name: {e}")))?
                    .to_owned();
                let attrs = parse_attr_spans(attrs, attrs_offset)?;
                on_event(ScanEvent::Open {
                    name,
                    attrs,
                    self_closing,
                    start,
                    end,
                })?;
            }
            Markup::Close { name } => {
                let name = std::str::from_utf8(name)
                    .map_err(|e| DawError::Malformed(format!("invalid utf-8 in closing tag: {e}")))?
                    .to_owned();
                on_event(ScanEvent::Close { name, start, end })?;
            }
            Markup::Other => {}
        }
        pos = end;
    }
    Ok(())
}

/// Tracks open XML element names across leaves and invokes callbacks only outside `BLOB_TAGS`
/// interiors while keeping the stack balanced on every `Open` and `Close` event.
#[derive(Debug, Default)]
pub(crate) struct XmlStack {
    frames: Vec<String>,
    blob_depth: usize,
}

impl XmlStack {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&mut self) {
        self.frames.clear();
        self.blob_depth = 0;
    }

    pub(crate) fn parent(&self) -> Option<&str> {
        self.frames.last().map(String::as_str)
    }

    pub(crate) fn grand_parent(&self) -> Option<&str> {
        self.frames
            .len()
            .checked_sub(2)
            .and_then(|i| self.frames.get(i))
            .map(String::as_str)
    }

    pub(crate) fn depth(&self) -> usize {
        self.frames.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn in_blob(&self) -> bool {
        self.blob_depth > 0
    }

    fn push(&mut self, name: String) {
        if BLOB_TAGS.contains(&name.as_str()) {
            self.blob_depth += 1;
        }
        self.frames.push(name);
    }

    fn pop(&mut self) {
        if let Some(name) = self.frames.pop()
            && BLOB_TAGS.contains(&name.as_str())
        {
            self.blob_depth -= 1;
        }
    }

    /// Scans one `LeafKind::Text` leaf, keeping the element stack balanced and invoking `on_event`
    /// only for tags outside any open `BLOB_TAGS` ancestor.
    ///
    /// During both `Open` and `Close` callbacks, `stack` reflects the ancestors of the current
    /// element (`parent()`, `grand_parent()`, `depth()`, and `is_empty()` match on open and close).
    pub(crate) fn scan_leaf(
        &mut self,
        xml: &[u8],
        mut on_event: impl FnMut(&XmlStack, &ScanEvent) -> Result<(), DawError>,
    ) -> Result<(), DawError> {
        scan_xml_tags(xml, |ev| {
            match &ev {
                ScanEvent::Open { self_closing, .. } => {
                    if !self.in_blob() {
                        on_event(self, &ev)?;
                    }
                    if !*self_closing && let ScanEvent::Open { name, .. } = ev {
                        self.push(name);
                    }
                }
                ScanEvent::Close { .. } => {
                    self.pop();
                    if !self.in_blob() {
                        on_event(self, &ev)?;
                    }
                }
            }
            Ok(())
        })
    }
}

fn parse_attr_spans(attrs: &[u8], base_offset: usize) -> Result<Vec<AttrSpan>, DawError> {
    iter_attrs(attrs)
        .map(|attr| {
            let key = std::str::from_utf8(attr.key)
                .map_err(|e| DawError::Malformed(format!("invalid utf-8 in attribute key: {e}")))?
                .to_owned();
            let value = std::str::from_utf8(attr.value)
                .map_err(|e| DawError::Malformed(format!("invalid utf-8 in attribute value: {e}")))?
                .to_owned();
            Ok(AttrSpan {
                key,
                val_start: base_offset + attr.val_start,
                val_end: base_offset + attr.val_end,
                value,
            })
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_xml_tags_rejects_stray_less_than_and_empty_tag_names() {
        let cases: [&[u8]; 3] = [
            b"<Ableton><LiveSet <Tracks></Tracks></LiveSet></Ableton>",
            b"<Ableton>< LiveSet/></Ableton>",
            b"<Ableton></></Ableton>",
        ];
        for xml in cases {
            assert!(
                matches!(scan_xml_tags(xml, |_| Ok(())), Err(DawError::Malformed(_))),
                "{:?} should be rejected as malformed",
                String::from_utf8_lossy(xml)
            );
        }
    }

    #[test]
    fn xml_stack_scan_leaf_skips_nested_tags_inside_blob_tags_on_open_and_close() {
        let xml = concat!(
            "<AudioTrack Id=\"1\">",
            "<ProcessorState>",
            "<Pointee Id=\"99\" />",
            "<Nested><Buffer><Deep /></Buffer></Nested>",
            "</ProcessorState>",
            "<TrackGroupId Value=\"7\" />",
            "</AudioTrack>",
        )
        .as_bytes();

        let mut stack = XmlStack::new();
        let mut seen = Vec::new();
        stack
            .scan_leaf(xml, |st, ev| {
                match ev {
                    ScanEvent::Open { name, .. } => {
                        seen.push((
                            "open",
                            name.clone(),
                            st.parent().map(str::to_owned),
                            st.grand_parent().map(str::to_owned),
                            st.depth(),
                            st.is_empty(),
                        ));
                    }
                    ScanEvent::Close { name, .. } => {
                        seen.push((
                            "close",
                            name.clone(),
                            st.parent().map(str::to_owned),
                            st.grand_parent().map(str::to_owned),
                            st.depth(),
                            st.is_empty(),
                        ));
                    }
                }
                Ok(())
            })
            .expect("valid xml");

        assert!(stack.is_empty());
        assert_eq!(
            seen,
            vec![
                ("open", "AudioTrack".to_owned(), None, None, 0, true),
                (
                    "open",
                    "ProcessorState".to_owned(),
                    Some("AudioTrack".to_owned()),
                    None,
                    1,
                    false
                ),
                (
                    "close",
                    "ProcessorState".to_owned(),
                    Some("AudioTrack".to_owned()),
                    None,
                    1,
                    false
                ),
                (
                    "open",
                    "TrackGroupId".to_owned(),
                    Some("AudioTrack".to_owned()),
                    None,
                    1,
                    false
                ),
                ("close", "AudioTrack".to_owned(), None, None, 0, true),
            ]
        );
    }
}
