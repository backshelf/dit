//! Splitting a set's XML into a tree of parts and leaves that concatenate back to the exact bytes.
//!
//! One pass over the bytes with a hand-written tag scanner, so every offset is exact. A part is a Gap until a
//! boundary element opens: any child of `<Tracks>` starts a Track part, and a `SECTION_TAGS` child of
//! `<LiveSet>` starts a Section part. The bytes since the previous markup's `>` move into the new part, and the
//! part ends after the boundary's closing tag (or with its self-closing tag), where a Gap starts again. Inside a
//! Track or Section part, the body of the outermost `BLOB_TAGS` element is a Blob leaf.

use dit_core::{DawError, Leaf, LeafKind, Part, PartKind, Tree};

use crate::xml_scan::{BLOB_TAGS, Markup, find_attr, read_markup};

/// Children of `<LiveSet>` that are a part of their own.
const SECTION_TAGS: [&[u8]; 4] = [b"MasterTrack", b"MainTrack", b"PreHearTrack", b"Scenes"];

pub(crate) fn split(doc: &[u8]) -> Result<Tree, DawError> {
    if doc.contains(&0) {
        return Err(malformed("document contains NUL bytes".to_string()));
    }
    let mut splitter = Splitter {
        doc,
        parts: Vec::new(),
        gap_start: 0,
        open: None,
    };
    let mut stack: Vec<&[u8]> = Vec::new();
    let mut saw_element = false;
    let mut prev_end = 0;
    while let Some(offset) = doc[prev_end..].iter().position(|&b| b == b'<') {
        let start = prev_end + offset;
        let (markup, end) = read_markup(doc, start)?;
        match markup {
            Markup::Open {
                name,
                attrs,
                self_closing,
            } => {
                saw_element = true;
                splitter.open_tag(&stack, name, attrs, self_closing, prev_end, end)?;
                if !self_closing {
                    stack.push(name);
                }
            }
            Markup::Close { name } => {
                match stack.pop() {
                    Some(top) if top == name => {}
                    Some(top) => {
                        return Err(malformed(format!(
                            "</{}> at byte {start} closes <{}>",
                            String::from_utf8_lossy(name),
                            String::from_utf8_lossy(top)
                        )));
                    }
                    None => {
                        return Err(malformed(format!(
                            "</{}> at byte {start} closes no element",
                            String::from_utf8_lossy(name)
                        )));
                    }
                }
                splitter.close_tag(stack.len(), start, end);
            }
            Markup::Other => {}
        }
        prev_end = end;
    }
    if let Some(top) = stack.last() {
        return Err(malformed(format!(
            "<{}> is never closed",
            String::from_utf8_lossy(top)
        )));
    }
    if !doc.is_empty() && !saw_element {
        return Err(malformed("document has no XML elements".to_string()));
    }
    Ok(splitter.finish())
}

/// The parts built so far, and the one being built.
struct Splitter<'a> {
    doc: &'a [u8],
    parts: Vec<Part>,
    /// Where the current Gap starts; meaningful only while `open` is `None`.
    gap_start: usize,
    open: Option<OpenPart>,
}

/// A Track or Section part whose boundary element has opened and not yet closed.
struct OpenPart {
    kind: PartKind,
    tag: String,
    id: Option<String>,
    /// The stack depth the boundary element opened at.
    depth: usize,
    leaves: Vec<Leaf>,
    /// Where the part's current Text leaf starts.
    text_start: usize,
    /// The outermost blob element open inside the part.
    blob: Option<OpenBlob>,
}

struct OpenBlob {
    tag: &'static str,
    /// The stack depth the blob element opened at.
    depth: usize,
    body_start: usize,
}

impl Splitter<'_> {
    /// Handles an open tag ending at `end`, with `stack` as it was before the tag and `prev_end` the end of the
    /// markup before it.
    fn open_tag(
        &mut self,
        stack: &[&[u8]],
        name: &[u8],
        attrs: &[u8],
        self_closing: bool,
        prev_end: usize,
        end: usize,
    ) -> Result<(), DawError> {
        if let Some(open) = &mut self.open {
            if open.blob.is_none()
                && !self_closing
                && let Some(tag) = BLOB_TAGS.into_iter().find(|tag| tag.as_bytes() == name)
            {
                open.blob = Some(OpenBlob {
                    tag,
                    depth: stack.len(),
                    body_start: end,
                });
            }
            return Ok(());
        }
        let Some(kind) = boundary(stack, name) else {
            return Ok(());
        };
        let tag = utf8(name)?;
        let id = match kind {
            PartKind::Track => find_attr(attrs, b"Id").map(utf8).transpose()?,
            _ => None,
        };
        self.close_gap(prev_end);
        if self_closing {
            let mut leaves = Vec::new();
            push_leaf(&mut leaves, LeafKind::Text, None, &self.doc[prev_end..end]);
            self.parts.push(Part {
                kind,
                tag: Some(tag),
                id,
                leaves,
            });
            self.gap_start = end;
        } else {
            self.open = Some(OpenPart {
                kind,
                tag,
                id,
                depth: stack.len(),
                leaves: Vec::new(),
                text_start: prev_end,
                blob: None,
            });
        }
        Ok(())
    }

    /// Handles a closing tag spanning `start..end`, with `depth` the stack depth after it popped.
    fn close_tag(&mut self, depth: usize, start: usize, end: usize) {
        let Some(open) = &mut self.open else {
            return;
        };
        if let Some(blob) = open.blob.take_if(|blob| blob.depth == depth)
            && blob.body_start < start
        {
            push_leaf(
                &mut open.leaves,
                LeafKind::Text,
                None,
                &self.doc[open.text_start..blob.body_start],
            );
            push_leaf(
                &mut open.leaves,
                LeafKind::Blob,
                Some(blob.tag.to_string()),
                &self.doc[blob.body_start..start],
            );
            open.text_start = start;
        }
        let Some(mut open) = self.open.take_if(|open| open.depth == depth) else {
            return;
        };
        push_leaf(
            &mut open.leaves,
            LeafKind::Text,
            None,
            &self.doc[open.text_start..end],
        );
        self.parts.push(Part {
            kind: open.kind,
            tag: Some(open.tag),
            id: open.id,
            leaves: open.leaves,
        });
        self.gap_start = end;
    }

    /// Ends the current Gap at `end`; an empty Gap is no part at all.
    fn close_gap(&mut self, end: usize) {
        let mut leaves = Vec::new();
        push_leaf(
            &mut leaves,
            LeafKind::Text,
            None,
            &self.doc[self.gap_start..end],
        );
        if !leaves.is_empty() {
            self.parts.push(Part {
                kind: PartKind::Gap,
                tag: None,
                id: None,
                leaves,
            });
        }
    }

    fn finish(mut self) -> Tree {
        self.close_gap(self.doc.len());
        Tree { parts: self.parts }
    }
}

/// The kind of part an element opening under `stack` starts, if it is a boundary.
fn boundary(stack: &[&[u8]], name: &[u8]) -> Option<PartKind> {
    match stack {
        [b"Ableton", b"LiveSet", b"Tracks"] => Some(PartKind::Track),
        [b"Ableton", b"LiveSet"] if SECTION_TAGS.contains(&name) => Some(PartKind::Section),
        _ => None,
    }
}

/// Appends a leaf unless `bytes` is empty: a tree never holds a zero-length leaf.
fn push_leaf(leaves: &mut Vec<Leaf>, kind: LeafKind, tag: Option<String>, bytes: &[u8]) {
    if !bytes.is_empty() {
        leaves.push(Leaf {
            kind,
            tag,
            bytes: bytes.to_vec(),
        });
    }
}

fn utf8(bytes: &[u8]) -> Result<String, DawError> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| malformed(format!("`{}` is not UTF-8", String::from_utf8_lossy(bytes))))
}

fn malformed(message: String) -> DawError {
    DawError::Malformed(message)
}
