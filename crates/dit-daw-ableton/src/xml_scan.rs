//! Shared byte-level XML markup scanner and attribute iterator for Ableton Live `.als` documents.
//!
//! Both `split` and `merge` operate directly on byte slices with exact offsets so untouched XML
//! and opaque plugin/sample blobs pass through byte-for-byte verbatim.

use dit_core::DawError;

/// Elements whose body is opaque plugin or sample state.
pub(crate) const BLOB_TAGS: [&str; 3] = ["Buffer", "ProcessorState", "ControllerState"];

/// Markup that ends at a fixed delimiter rather than at a `>` outside quotes, and never changes
/// the element stack.
pub(crate) const DELIMITED: [(&[u8], &[u8], &str); 3] = [
    (b"<!--", b"-->", "comment"),
    (b"<![CDATA[", b"]]>", "CDATA section"),
    (b"<?", b"?>", "processing instruction"),
];

pub(crate) enum Markup<'a> {
    Open {
        name: &'a [u8],
        attrs: &'a [u8],
        self_closing: bool,
    },
    Close {
        name: &'a [u8],
    },
    /// A comment, CDATA section, processing instruction, or declaration.
    Other,
}

/// Finds the first occurrence of `needle` in `haystack` starting at or after byte offset `from`.
pub(crate) fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= haystack.len()).then_some(from);
    }
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// Reads the markup whose `<` is at `start`, returning it and the offset just past its end.
pub(crate) fn read_markup(doc: &[u8], start: usize) -> Result<(Markup<'_>, usize), DawError> {
    let rest = &doc[start..];
    for (open, close, what) in DELIMITED {
        if rest.starts_with(open) {
            let end = find_bytes(doc, close, start + open.len())
                .ok_or_else(|| malformed(format!("unterminated {what} at byte {start}")))?;
            return Ok((Markup::Other, end + close.len()));
        }
    }
    let end = tag_end(doc, start)?;
    let inner = &doc[start + 1..end - 1];
    if inner.starts_with(b"!") {
        return Ok((Markup::Other, end));
    }
    if let Some(name) = inner.strip_prefix(b"/") {
        let name = name.trim_ascii_end();
        if name.is_empty() {
            return Err(malformed(format!(
                "closing tag at byte {start} has no name"
            )));
        }
        return Ok((Markup::Close { name }, end));
    }
    let (body, self_closing) = match inner.strip_suffix(b"/") {
        Some(body) => (body, true),
        None => (inner, false),
    };
    let name_len = body
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(body.len());
    let (name, attrs) = body.split_at(name_len);
    if name.is_empty() {
        return Err(malformed(format!("tag at byte {start} has no name")));
    }
    Ok((
        Markup::Open {
            name,
            attrs,
            self_closing,
        },
        end,
    ))
}

/// The offset just past the `>` ending the tag whose `<` is at `start`: the first `>` outside a
/// quoted value.
fn tag_end(doc: &[u8], start: usize) -> Result<usize, DawError> {
    let mut quote = None;
    for (i, &b) in doc.iter().enumerate().skip(start + 1) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Ok(i + 1),
            None if b == b'<' => {
                return Err(malformed(format!(
                    "tag at byte {start} is cut off by `<` at byte {i}"
                )));
            }
            None => {}
        }
    }
    Err(malformed(format!("unterminated tag at byte {start}")))
}

/// A zero-copy attribute slice paired with value byte offsets relative to the `attrs` slice passed
/// to [`iter_attrs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawAttr<'a> {
    pub(crate) key: &'a [u8],
    pub(crate) value: &'a [u8],
    pub(crate) val_start: usize,
    pub(crate) val_end: usize,
}

pub(crate) struct RawAttrs<'a> {
    attrs: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for RawAttrs<'a> {
    type Item = RawAttr<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let attrs = self.attrs;
        let mut i = self.pos;
        while i < attrs.len() && attrs[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= attrs.len() {
            self.pos = attrs.len();
            return None;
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
            self.pos = attrs.len();
            return None;
        }
        i += 1;
        while i < attrs.len() && attrs[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= attrs.len() || (attrs[i] != b'"' && attrs[i] != b'\'') {
            self.pos = attrs.len();
            return None;
        }
        let quote = attrs[i];
        i += 1;
        let val_start = i;
        let Some(rel_end) = attrs[val_start..].iter().position(|&b| b == quote) else {
            self.pos = attrs.len();
            return None;
        };
        let val_end = val_start + rel_end;
        self.pos = val_end + 1;
        Some(RawAttr {
            key: &attrs[key_start..key_end],
            value: &attrs[val_start..val_end],
            val_start,
            val_end,
        })
    }
}

/// Iterates over well-formed `key="value"` / `key='value'` attributes in `attrs` without
/// allocating.
pub(crate) fn iter_attrs(attrs: &[u8]) -> RawAttrs<'_> {
    RawAttrs { attrs, pos: 0 }
}

/// Returns the raw value of attribute `name` in `attrs`, as written, if it is present and well
/// formed.
pub(crate) fn find_attr<'a>(attrs: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    iter_attrs(attrs).find_map(|attr| (attr.key == name).then_some(attr.value))
}

fn malformed(message: String) -> DawError {
    DawError::Malformed(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_markup_rejects_stray_less_than_inside_tag() {
        let xml = b"<Ableton><LiveSet <Tracks></Tracks></LiveSet></Ableton>";
        let err = read_markup(xml, 9).err().expect("stray `<` must fail");
        assert!(
            matches!(err, DawError::Malformed(ref msg) if msg.contains("cut off by `<`")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn read_markup_rejects_empty_open_and_close_tag_names() {
        let open_err = read_markup(b"< LiveSet/>", 0)
            .err()
            .expect("empty open tag name must fail");
        assert!(
            matches!(open_err, DawError::Malformed(ref msg) if msg.contains("has no name")),
            "unexpected error: {open_err:?}"
        );

        let close_err = read_markup(b"</>", 0)
            .err()
            .expect("empty close tag name must fail");
        assert!(
            matches!(close_err, DawError::Malformed(ref msg) if msg.contains("has no name")),
            "unexpected error: {close_err:?}"
        );

        let ws_close_err = read_markup(b"</   >", 0)
            .err()
            .expect("whitespace-only close tag name must fail");
        assert!(
            matches!(ws_close_err, DawError::Malformed(ref msg) if msg.contains("has no name")),
            "unexpected error: {ws_close_err:?}"
        );
    }

    #[test]
    fn read_markup_allows_less_than_inside_quoted_attribute_values() {
        let xml = b"<Name Value=\"a < b > c\" />";
        let (markup, end) = read_markup(xml, 0).expect("quoted `<` and `>` are valid");
        assert_eq!(end, xml.len());
        match markup {
            Markup::Open {
                name,
                attrs,
                self_closing,
            } => {
                assert_eq!(name, b"Name");
                assert!(self_closing);
                assert_eq!(find_attr(attrs, b"Value"), Some(b"a < b > c".as_slice()));
            }
            _ => panic!("expected Markup::Open"),
        }
    }

    #[test]
    fn iter_attrs_yields_exact_zero_copy_value_spans() {
        let attrs = b" Id=\"42\" Value = 'hello' ";
        let items: Vec<RawAttr<'_>> = iter_attrs(attrs).collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].key, b"Id");
        assert_eq!(items[0].value, b"42");
        assert_eq!(&attrs[items[0].val_start..items[0].val_end], b"42");
        assert_eq!(items[1].key, b"Value");
        assert_eq!(items[1].value, b"hello");
        assert_eq!(&attrs[items[1].val_start..items[1].val_end], b"hello");
    }
}
