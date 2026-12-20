//! Reusable streaming XML primitives shared by `als` and `dit-daw-ableton`.
//!
//! Owns [`Path`], [`Tag`], [`Visitor`], [`walk_bytes`], [`walk_reader`], and entity decoding
//! ([`decode_entities`]). Does not know about Ableton's domain types.

use std::borrow::Cow;
use std::io::BufRead;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::error::AlsError;

/// The open tags from the root down to, and including, the element an event is about.
#[derive(Debug)]
pub struct Path<'a>(&'a [String]);

impl<'a> Path<'a> {
    /// Wraps an open-tag stack slice as a [`Path`].
    pub fn new(stack: &'a [String]) -> Self {
        Self(stack)
    }

    /// Number of open elements on the stack (root = 1).
    pub fn depth(&self) -> usize {
        self.0.len()
    }

    /// The tag at `depth`, 0 being the root element.
    pub fn at(&self, depth: usize) -> Option<&str> {
        self.0.get(depth).map(String::as_str)
    }

    /// The innermost (current) element tag name.
    pub fn current(&self) -> Option<&str> {
        self.0.last().map(String::as_str)
    }

    /// Whether the path is exactly `pattern`, tag for tag. A pattern element
    /// is a tag name, `a|b` for alternatives, or `*` for any tag.
    pub fn is(&self, pattern: &[&str]) -> bool {
        self.0.len() == pattern.len() && self.starts_with(pattern)
    }

    /// Whether the path begins with `pattern`, under the same pattern rules as [`Path::is`].
    pub fn starts_with(&self, pattern: &[&str]) -> bool {
        self.0.len() >= pattern.len()
            && self
                .0
                .iter()
                .zip(pattern)
                .all(|(tag, want)| tag_matches(tag, want))
    }
}

fn tag_matches(tag: &str, want: &str) -> bool {
    want == "*" || want.split('|').any(|alternative| alternative == tag)
}

/// The attributes of the element an event is about.
#[derive(Debug)]
pub struct Tag<'a>(&'a BytesStart<'a>);

impl<'a> Tag<'a> {
    /// Wraps a `quick-xml` start/empty element.
    pub fn new(element: &'a BytesStart<'a>) -> Self {
        Self(element)
    }

    /// The named attribute's value with character and entity references decoded, or `None` when
    /// the element has no such attribute.
    pub fn attr(&self, name: &str) -> Option<String> {
        let attribute = self
            .0
            .attributes()
            .filter_map(Result::ok)
            .find(|attribute| attribute.key.as_ref() == name)?;
        Some(decode_entities(&attribute.value).into_owned())
    }

    /// Parses the named attribute as an `f64` when present and finite.
    pub fn attr_f64(&self, name: &str) -> Option<f64> {
        self.attr(name)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    }

    /// Parses the named attribute as an `i64` when present.
    pub fn attr_i64(&self, name: &str) -> Option<i64> {
        self.attr(name)?.trim().parse::<i64>().ok()
    }

    /// Parses the named attribute as a `u64` when present.
    pub fn attr_u64(&self, name: &str) -> Option<u64> {
        self.attr(name)?.trim().parse::<u64>().ok()
    }

    /// Parses the named attribute as an `i32` when present.
    pub fn attr_i32(&self, name: &str) -> Option<i32> {
        self.attr(name)?.trim().parse::<i32>().ok()
    }

    /// Parses the named attribute as a `u32` when present.
    pub fn attr_u32(&self, name: &str) -> Option<u32> {
        self.attr(name)?.trim().parse::<u32>().ok()
    }

    /// Parses the named attribute as a `bool` (`"true"` / `"false"`).
    pub fn attr_bool(&self, name: &str) -> Option<bool> {
        match self.attr(name)?.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    /// Convenience for Ableton's ubiquitous `<Element Value="..." />` attribute.
    pub fn value(&self) -> Option<String> {
        self.attr("Value")
    }

    /// Convenience for `<Element Value="..." />` parsed as `f64`.
    pub fn value_f64(&self) -> Option<f64> {
        self.attr_f64("Value")
    }

    /// Convenience for `<Element Value="..." />` parsed as `i64`.
    pub fn value_i64(&self) -> Option<i64> {
        self.attr_i64("Value")
    }

    /// Convenience for `<Element Value="..." />` parsed as `u64`.
    pub fn value_u64(&self) -> Option<u64> {
        self.attr_u64("Value")
    }

    /// Convenience for `<Element Value="..." />` parsed as `bool`.
    pub fn value_bool(&self) -> Option<bool> {
        self.attr_bool("Value")
    }

    /// Returns a slice-borrowed reference to the underlying `quick-xml` element.
    pub fn raw(&self) -> &'a BytesStart<'a> {
        self.0
    }
}

/// Event-driven XML visitor fed by [`walk_bytes`] or [`walk_reader`].
pub trait Visitor {
    /// An element opened; `path` ends with its tag. An empty element (`<A/>`) opens and closes.
    fn start(&mut self, path: &Path<'_>, tag: &Tag<'_>);

    /// Character text inside the current open element.
    fn text(&mut self, _path: &Path<'_>, _text: &str) {}

    /// An element closed; `path` still ends with its tag.
    fn end(&mut self, _path: &Path<'_>) {}
}

/// Streams XML from an in-memory byte slice to one or more [`Visitor`]s in a single pass.
pub fn walk_bytes(doc: &[u8], visitors: &mut [&mut dyn Visitor]) -> Result<(), AlsError> {
    let mut xml = Reader::from_reader(doc);
    let mut stack: Vec<String> = Vec::new();
    let mut seen_root = false;

    loop {
        match xml.read_event().map_err(malformed)? {
            Event::Start(element) => {
                stack.push(element.name().as_ref().to_string());
                seen_root = true;
                open(visitors, &stack, &element);
            }
            Event::Empty(element) => {
                stack.push(element.name().as_ref().to_string());
                seen_root = true;
                open(visitors, &stack, &element);
                close(visitors, &stack);
                stack.pop();
            }
            Event::Text(text) => {
                let path = Path(&stack);
                for visitor in visitors.iter_mut() {
                    visitor.text(&path, text.as_ref());
                }
            }
            Event::End(_) => {
                close(visitors, &stack);
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }

    finish_walk(&stack, seen_root)
}

/// Streams XML from any [`BufRead`] source using a reusable byte buffer (zero DOM).
pub fn walk_reader<R: BufRead>(
    reader: R,
    visitors: &mut [&mut dyn Visitor],
) -> Result<(), AlsError> {
    let mut xml = Reader::from_reader(reader);
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut stack: Vec<String> = Vec::new();
    let mut seen_root = false;

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf).map_err(malformed)? {
            Event::Start(element) => {
                stack.push(element.name().as_ref().to_string());
                seen_root = true;
                open(visitors, &stack, &element);
            }
            Event::Empty(element) => {
                stack.push(element.name().as_ref().to_string());
                seen_root = true;
                open(visitors, &stack, &element);
                close(visitors, &stack);
                stack.pop();
            }
            Event::Text(text) => {
                let path = Path(&stack);
                for visitor in visitors.iter_mut() {
                    visitor.text(&path, text.as_ref());
                }
            }
            Event::End(_) => {
                close(visitors, &stack);
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }

    finish_walk(&stack, seen_root)
}

fn finish_walk(stack: &[String], seen_root: bool) -> Result<(), AlsError> {
    if !stack.is_empty() {
        return Err(AlsError::Malformed(format!(
            "unclosed element <{}>",
            stack.last().map_or("", String::as_str)
        )));
    }
    if !seen_root {
        return Err(AlsError::Malformed("no root element".to_string()));
    }
    Ok(())
}

fn open(visitors: &mut [&mut dyn Visitor], stack: &[String], element: &BytesStart<'_>) {
    let (path, tag) = (Path(stack), Tag(element));
    for visitor in visitors.iter_mut() {
        visitor.start(&path, &tag);
    }
}

fn close(visitors: &mut [&mut dyn Visitor], stack: &[String]) {
    let path = Path(stack);
    for visitor in visitors.iter_mut() {
        visitor.end(&path);
    }
}

fn malformed(error: impl std::fmt::Display) -> AlsError {
    AlsError::Malformed(error.to_string())
}

/// Decodes the five predefined XML entities and decimal/hex numeric character references.
///
/// References that name no valid Unicode scalar value (past U+10FFFF or a surrogate) or unknown
/// named entities are left verbatim rather than failing the parse.
pub fn decode_entities(text: &str) -> Cow<'_, str> {
    const ENTITY_REACH: usize = 32;
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        match rest
            .bytes()
            .take(ENTITY_REACH)
            .position(|byte| byte == b';')
            .and_then(|end| entity_char(&rest[1..end]).map(|character| (character, end)))
        {
            Some((character, end)) => {
                out.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn entity_char(body: &str) -> Option<char> {
    match body {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let digits = body.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => parse_digits(hex, 16)?,
                None => parse_digits(digits, 10)?,
            };
            char::from_u32(code)
        }
    }
}

fn parse_digits(digits: &str, radix: u32) -> Option<u32> {
    if digits.is_empty() || !digits.chars().all(|digit| digit.is_digit(radix)) {
        return None;
    }
    u32::from_str_radix(digits, radix).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_predefined_entities_and_numeric_references() {
        assert_eq!(
            decode_entities("Drums &amp; Bass &lt;1&gt; &quot;x&quot; &apos;y&apos;"),
            "Drums & Bass <1> \"x\" 'y'"
        );
        assert_eq!(decode_entities("a&#38;b &#x26; &#X41; &#65;"), "a&b & A A");
    }

    #[test]
    fn long_run_of_ampersands_stays_linear() {
        let text = "&".repeat(100_000);
        let closed = format!("{text}&amp;");
        assert_eq!(decode_entities(&text), text);
        assert_eq!(decode_entities(&closed), format!("{text}&"));
    }

    #[test]
    fn leaves_invalid_references_verbatim() {
        for text in [
            "&#1114112;",
            "&#x110000;",
            "&#xD800;",
            "&#99999999999;",
            "&#;",
            "&#x;",
            "&#-1;",
            "&nbsp;",
            "a & b",
            "&amp",
        ] {
            assert_eq!(decode_entities(text), text, "{text}");
        }
        assert_eq!(decode_entities("&#x10FFFF;"), "\u{10FFFF}");
        assert_eq!(decode_entities("&amp;lt;"), "&lt;");
    }

    #[test]
    fn path_matches_alternatives_and_wildcards() {
        let stack: Vec<String> = ["Ableton", "LiveSet", "MainTrack"]
            .map(String::from)
            .to_vec();
        let path = Path::new(&stack);
        assert!(path.is(&["*", "LiveSet", "MainTrack|MasterTrack"]));
        assert!(!path.is(&["*", "LiveSet"]));
        assert!(path.starts_with(&["Ableton", "LiveSet"]));
        assert!(!path.starts_with(&["Ableton", "Tracks"]));
        assert_eq!(path.depth(), 3);
        assert_eq!(path.at(1), Some("LiveSet"));
        assert_eq!(path.at(3), None);
    }
}
