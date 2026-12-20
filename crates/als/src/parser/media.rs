//! Streaming `<FileRef>` and `<SampleRef>` parser supporting Live 10–13 schemas.
//!
//! Owns [`FileRefBuilder`] (reusable both inside the streaming [`crate::parser`] and in
//! `dit-daw-ableton`'s visitor) plus [`parse_file_ref`] and [`parse_sample_ref`]. Always ignores
//! nested `<SourceContext>` elements so stale origin paths never shadow the active file reference.

use std::io::BufRead;

use crate::error::AlsError;
use crate::ir::AlsFileRef;
use crate::parser::stream::{AttrsExt, StreamEvent, XmlStream};

/// Stateful accumulator for a single `<FileRef>` element across Live 10 (`RelativePathElement`)
/// and Live 11+ (`RelativePath Value="..."`) schemas.
#[derive(Debug, Default, Clone)]
pub struct FileRefBuilder {
    path: Option<String>,
    relative_path: Option<String>,
    name: Option<String>,
    relative_path_type: Option<i32>,
    has_relative_path: Option<bool>,
    live_pack_name: Option<String>,
    live_pack_id: Option<String>,
    original_file_size: Option<u64>,
    original_crc: Option<u64>,
    file_type: Option<i32>,
    /// Directory components from Live 10 `<RelativePath><RelativePathElement Dir="..."/>`.
    dirs: Vec<String>,
}

impl FileRefBuilder {
    /// Feeds a direct child of `<FileRef>` (depth 1 inside `<FileRef>`).
    pub fn feed_child(&mut self, tag: &str, value: Option<&str>) {
        match tag {
            "Path" => set_once_str(&mut self.path, value),
            "RelativePath" => set_once_str(&mut self.relative_path, value),
            "Name" => set_once_str(&mut self.name, value),
            "RelativePathType" => {
                if self.relative_path_type.is_none() {
                    self.relative_path_type = value.and_then(|v| v.trim().parse().ok());
                }
            }
            "HasRelativePath" => {
                if self.has_relative_path.is_none() {
                    self.has_relative_path = value.map(|v| v.trim().eq_ignore_ascii_case("true"));
                }
            }
            "LivePackName" => set_once_str(&mut self.live_pack_name, value),
            "LivePackId" => set_once_str(&mut self.live_pack_id, value),
            "OriginalFileSize" => {
                if self.original_file_size.is_none() {
                    self.original_file_size = value
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                }
            }
            "OriginalCrc" => {
                if self.original_crc.is_none() {
                    self.original_crc = value
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                }
            }
            "Type" if self.file_type.is_none() => {
                self.file_type = value.and_then(|v| v.trim().parse().ok());
            }
            _ => {}
        }
    }

    /// Feeds a Live 10 `<RelativePathElement Dir="..." />` child of `<FileRef><RelativePath>`.
    pub fn push_relative_dir(&mut self, dir: String) {
        self.dirs.push(dir);
    }

    /// Finalizes the accumulated fields into an [`AlsFileRef`].
    pub fn build(self) -> AlsFileRef {
        let non_empty = |opt: Option<String>| opt.filter(|s| !s.is_empty());
        let name = non_empty(self.name);
        let direct_rel = non_empty(self.relative_path);
        let has_rel = self.has_relative_path.unwrap_or(false);
        let element_rel = if direct_rel.is_none() {
            name.as_deref().and_then(|n| {
                build_live_10_relative(self.relative_path_type, has_rel, &self.dirs, n)
            })
        } else {
            None
        };
        AlsFileRef {
            path: non_empty(self.path),
            relative_path: direct_rel.or(element_rel),
            name,
            relative_path_type: self.relative_path_type,
            has_relative_path: has_rel,
            live_pack_name: non_empty(self.live_pack_name),
            live_pack_id: non_empty(self.live_pack_id),
            original_file_size: self.original_file_size,
            original_crc: self.original_crc,
            file_type: self.file_type,
        }
    }
}

/// Joins Live 10 `<RelativePathElement Dir="..."/>` entries with `<Name>` when the ref is
/// project-relative (`RelativePathType == 3`, `HasRelativePath == true`, and no upward `""` step).
fn build_live_10_relative(
    relative_path_type: Option<i32>,
    has_rel: bool,
    dirs: &[String],
    name: &str,
) -> Option<String> {
    if relative_path_type != Some(3) || !has_rel || dirs.iter().any(String::is_empty) {
        return None;
    }
    let mut parts: Vec<&str> = dirs.iter().map(String::as_str).collect();
    parts.push(name);
    Some(parts.join("/"))
}

fn set_once_str(slot: &mut Option<String>, value: Option<&str>) {
    if slot.is_none()
        && let Some(v) = value
    {
        *slot = Some(v.to_string());
    }
}

/// Parses an already-opened `<FileRef>` element from the XML stream.
pub(crate) fn parse_file_ref<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<AlsFileRef, AlsError> {
    let mut builder = FileRefBuilder::default();
    if is_empty {
        return Ok(builder.build());
    }

    let mut depth: usize = 1;
    let mut in_relative_path = false;
    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, attrs } => {
                if depth == 1 {
                    builder.feed_child(&name, attrs.value());
                    if name == "RelativePath" {
                        in_relative_path = true;
                    }
                } else if depth == 2 && in_relative_path && name == "RelativePathElement" {
                    builder.push_relative_dir(attrs.attr("Dir").unwrap_or_default().to_string());
                }
                depth += 1;
            }
            StreamEvent::Empty { name, attrs } => {
                if depth == 1 {
                    builder.feed_child(&name, attrs.value());
                } else if depth == 2 && in_relative_path && name == "RelativePathElement" {
                    builder.push_relative_dir(attrs.attr("Dir").unwrap_or_default().to_string());
                }
            }
            StreamEvent::End { name } => {
                depth -= 1;
                if depth == 1 && name == "RelativePath" {
                    in_relative_path = false;
                }
            }
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <FileRef>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(builder.build())
}

/// Parses an already-opened `<SampleRef>` element, reading only its direct `<FileRef>` child and
/// skipping `<SourceContext>` and other metadata cleanly.
pub(crate) fn parse_sample_ref<R: BufRead>(
    stream: &mut XmlStream<R>,
    is_empty: bool,
) -> Result<Option<AlsFileRef>, AlsError> {
    if is_empty {
        return Ok(None);
    }
    let mut file_ref: Option<AlsFileRef> = None;
    let mut depth: usize = 1;

    while depth > 0 {
        match stream.next_event()? {
            StreamEvent::Start { name, .. } => {
                if depth == 1 && name == "FileRef" {
                    let parsed = parse_file_ref(stream, false)?;
                    if !parsed.is_empty() {
                        file_ref = Some(parsed);
                    }
                } else if depth == 1 && name == "SourceContext" {
                    stream.skip_element()?;
                } else {
                    depth += 1;
                }
            }
            StreamEvent::Empty { .. } => {}
            StreamEvent::End { .. } => depth -= 1,
            StreamEvent::Eof => {
                return Err(AlsError::Malformed(
                    "unexpected EOF inside <SampleRef>".to_string(),
                ));
            }
            StreamEvent::Text(_) => {}
        }
    }

    Ok(file_ref)
}
