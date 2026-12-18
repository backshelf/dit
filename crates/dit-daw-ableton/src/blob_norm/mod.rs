//! Diff-time canonical digests for opaque Ableton Live plugin state blobs.
//!
//! Stored `.dit/objects/` leaves are never modified; normalization runs strictly when two paired
//! `LeafKind::Blob` leaves have different object ids so volatile runtime state (ZIP DOS mtimes,
//! live LFO phases, session timestamps, VST3 editor controller state) does not cause phantom diffs.

mod kontakt;
mod plist_zip;
mod soundtoys;
mod vst3_controller;
mod xfer;

use quick_xml::Reader;
use quick_xml::events::Event;
use sha2::{Digest, Sha256};

/// One top-level entry from an Apple XML plist `<dict>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlistEntry {
    pub(super) key: String,
    pub(super) kind: PlistValueKind,
    /// Inner text bytes for scalar tags (`<data>`, `<string>`, `<integer>`, `<real>`, `<date>`),
    /// raw XML slice for nested containers (`<dict>`, `<array>`), or empty for `<true/>`/`<false/>`.
    pub(super) value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PlistValueKind {
    Data,
    String,
    Other(String),
}

/// Parsed view of a single `Blob` leaf passed to each [`BlobNormalizer`].
pub(super) struct BlobContext<'a> {
    pub(super) tag: Option<&'a str>,
    pub(super) decoded: &'a [u8],
    pub(super) plist: Option<&'a [PlistEntry]>,
}

/// One format-specific normalizer in the registry. Returns `Some(digest)` when it recognizes and
/// successfully normalizes the blob, or `None` to let the next normalizer or raw fallback run.
pub(super) trait BlobNormalizer: Sync {
    fn normalize(&self, ctx: &BlobContext<'_>) -> Option<[u8; 32]>;
}

const NORMALIZERS: &[&dyn BlobNormalizer] = &[
    &vst3_controller::Vst3ControllerNormalizer,
    &plist_zip::PlistZipNormalizer,
    &xfer::XferNormalizer,
    &kontakt::KontaktNormalizer,
    &soundtoys::SoundtoysNormalizer,
];

/// Computes the canonical diff digest for one Ableton `Blob` leaf.
/// Falls back to SHA-256 of `raw_leaf_bytes` whenever the leaf is not recognized or fails parsing.
pub(crate) fn blob_diff_digest(tag: Option<&str>, raw_leaf_bytes: &[u8]) -> [u8; 32] {
    if tag == Some("ControllerState")
        && let Some(digest) = vst3_controller::Vst3ControllerNormalizer.normalize(&BlobContext {
            tag,
            decoded: &[],
            plist: None,
        })
    {
        return digest;
    }

    let Some(decoded) = decode_hex(raw_leaf_bytes) else {
        return Sha256::digest(raw_leaf_bytes).into();
    };
    let plist = looks_like_xml_plist(&decoded)
        .then(|| parse_xml_plist_dict(&decoded))
        .flatten();
    let ctx = BlobContext {
        tag,
        decoded: &decoded,
        plist: plist.as_deref(),
    };

    for normalizer in NORMALIZERS {
        if let Some(digest) = normalizer.normalize(&ctx) {
            return digest;
        }
    }
    Sha256::digest(raw_leaf_bytes).into()
}

/// Decodes Ableton's whitespace-separated hex blob body into raw bytes.
pub(super) fn decode_hex(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() / 2);
    let mut hi: Option<u8> = None;
    for &byte in raw {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let nibble = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        match hi.take() {
            None => hi = Some(nibble),
            Some(high) => out.push((high << 4) | nibble),
        }
    }
    if hi.is_some() {
        return None;
    }
    Some(out)
}

/// Decodes RFC 4648 base64, ignoring ASCII whitespace.
pub(super) fn decode_base64(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((raw.len() * 3) / 4);
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;

    for &byte in raw {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            pad += 1;
            buf[count] = 0;
            count += 1;
        } else {
            if pad > 0 {
                return None;
            }
            let val = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            buf[count] = val;
            count += 1;
        }
        if count == 4 {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if pad < 2 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
            }
            if pad == 0 {
                out.push((buf[2] << 6) | buf[3]);
            }
            if pad > 2 {
                return None;
            }
            count = 0;
            pad = 0;
        }
    }
    if count != 0 {
        return None;
    }
    Some(out)
}

fn looks_like_xml_plist(bytes: &[u8]) -> bool {
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |i| &bytes[i..]);
    trimmed.starts_with(b"<?xml")
        || trimmed.starts_with(b"<!DOCTYPE plist")
        || trimmed.starts_with(b"<plist")
}

/// Parses top-level `<key>` / value pairs from an Apple XML `<plist><dict>...</dict></plist>`.
pub(super) fn parse_xml_plist_dict(xml: &[u8]) -> Option<Vec<PlistEntry>> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);

    let mut depth: usize = 0;
    let mut in_root_dict = false;
    let mut reading_key = false;
    let mut current_key = String::new();
    let mut pending_key: Option<String> = None;

    // When reading a top-level value (depth >= 2 inside root <dict>).
    struct ActiveValue {
        kind: PlistValueKind,
        start_depth: usize,
        bytes: Vec<u8>,
    }
    let mut active: Option<ActiveValue> = None;
    let mut entries = Vec::new();
    let mut buf = Vec::new();

    loop {
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                depth += 1;

                if depth == 2 && name == "dict" && !in_root_dict {
                    in_root_dict = true;
                    continue;
                }
                if !in_root_dict {
                    continue;
                }
                if let Some(val) = active.as_mut() {
                    val.bytes.push(b'<');
                    val.bytes.extend_from_slice(e.as_bytes());
                    val.bytes.push(b'>');
                    continue;
                }
                if depth == 3 {
                    if name == "key" {
                        reading_key = true;
                        current_key.clear();
                    } else if pending_key.is_some() {
                        let kind = match name.as_str() {
                            "data" => PlistValueKind::Data,
                            "string" => PlistValueKind::String,
                            _ => PlistValueKind::Other(name),
                        };
                        active = Some(ActiveValue {
                            kind,
                            start_depth: depth,
                            bytes: Vec::new(),
                        });
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name().as_ref().to_owned();
                if !in_root_dict {
                    continue;
                }
                if let Some(val) = active.as_mut() {
                    val.bytes.push(b'<');
                    val.bytes.extend_from_slice(e.as_bytes());
                    val.bytes.extend_from_slice(b"/>");
                } else if depth == 2
                    && let Some(key) = pending_key.take()
                {
                    let kind = match name.as_str() {
                        "data" => PlistValueKind::Data,
                        "string" => PlistValueKind::String,
                        _ => PlistValueKind::Other(name),
                    };
                    entries.push(PlistEntry {
                        key,
                        kind,
                        value: Vec::new(),
                    });
                }
            }
            Ok(Event::Text(e)) => {
                let text: &str = e.as_ref();
                if reading_key {
                    current_key.push_str(text);
                } else if let Some(val) = active.as_mut() {
                    val.bytes.extend_from_slice(text.as_bytes());
                }
            }
            Ok(Event::CData(e)) => {
                if let Some(val) = active.as_mut() {
                    val.bytes.extend_from_slice(e.as_ref().as_bytes());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                let raw: &str = e.as_ref();
                if reading_key {
                    current_key.push('&');
                    current_key.push_str(raw);
                    current_key.push(';');
                } else if let Some(val) = active.as_mut() {
                    val.bytes.push(b'&');
                    val.bytes.extend_from_slice(raw.as_bytes());
                    val.bytes.push(b';');
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name().as_ref().to_owned();
                if reading_key && depth == 3 && name == "key" {
                    reading_key = false;
                    pending_key = Some(std::mem::take(&mut current_key));
                } else if let Some(val) = active.as_mut() {
                    if depth == val.start_depth {
                        let finished = active.take().unwrap();
                        if let Some(key) = pending_key.take() {
                            entries.push(PlistEntry {
                                key,
                                kind: finished.kind,
                                value: finished.bytes,
                            });
                        }
                    } else {
                        val.bytes.extend_from_slice(b"</");
                        val.bytes.extend_from_slice(name.as_bytes());
                        val.bytes.push(b'>');
                    }
                } else if depth == 2 && in_root_dict {
                    in_root_dict = false;
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }

    (!entries.is_empty()).then_some(entries)
}

pub(super) enum PlistHashAction {
    KeepRaw,
    ReplaceDigest([u8; 32]),
    Skip,
}

/// Hashes all top-level plist entries in order, delegating per-entry overrides to `decide`.
pub(super) fn hash_plist_with(
    domain: &[u8],
    entries: &[PlistEntry],
    mut decide: impl FnMut(&PlistEntry) -> PlistHashAction,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    for entry in entries {
        let action = decide(entry);
        if matches!(action, PlistHashAction::Skip) {
            continue;
        }
        update_len_prefixed(&mut hasher, entry.key.as_bytes());
        let kind_tag: &[u8] = match &entry.kind {
            PlistValueKind::Data => b"data",
            PlistValueKind::String => b"string",
            PlistValueKind::Other(other) => other.as_bytes(),
        };
        update_len_prefixed(&mut hasher, kind_tag);
        match action {
            PlistHashAction::KeepRaw => {
                hasher.update([0u8]);
                if entry.kind == PlistValueKind::Data {
                    // Ignore insignificant base64 line-wrap whitespace differences.
                    for &b in &entry.value {
                        if !b.is_ascii_whitespace() {
                            hasher.update([b]);
                        }
                    }
                } else {
                    update_len_prefixed(&mut hasher, &entry.value);
                }
            }
            PlistHashAction::ReplaceDigest(digest) => {
                hasher.update([1u8]);
                hasher.update(digest);
            }
            PlistHashAction::Skip => unreachable!(),
        }
    }
    hasher.finalize().into()
}

pub(super) fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
pub(super) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
pub(super) fn encode_hex_blob(bytes: &[u8]) -> Vec<u8> {
    hex::encode_upper(bytes).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_binary_blob_falls_back_to_raw_sha256() {
        let raw = b"\n\tDEADBEEF01020304\n";
        let expected: [u8; 32] = Sha256::digest(raw).into();
        assert_eq!(blob_diff_digest(Some("Buffer"), raw), expected);
    }

    #[test]
    fn invalid_hex_falls_back_to_raw_sha256() {
        let raw = b"not-valid-hex!";
        let expected: [u8; 32] = Sha256::digest(raw).into();
        assert_eq!(blob_diff_digest(Some("ProcessorState"), raw), expected);
    }

    #[test]
    fn base64_round_trips_all_padding_cases() {
        for sample in [
            &b""[..],
            &b"a"[..],
            &b"ab"[..],
            &b"abc"[..],
            &b"hello world!"[..],
        ] {
            let encoded = encode_base64(sample);
            let with_ws = format!("  {encoded}\n\t");
            assert_eq!(decode_base64(with_ws.as_bytes()).as_deref(), Some(sample));
        }
        assert!(decode_base64(b"!!!").is_none());
        assert!(decode_base64(b"abc").is_none());
    }

    #[test]
    fn plist_parser_preserves_nested_dicts_as_single_entry() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>element-name</key>
  <dict><key>0</key><string>Inner</string></dict>
  <key>name</key>
  <string>Serum 2</string>
</dict>
</plist>"#;
        let entries = parse_xml_plist_dict(xml).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "element-name");
        assert_eq!(entries[1].key, "name");
        assert_eq!(entries[1].value, b"Serum 2");
    }
}
