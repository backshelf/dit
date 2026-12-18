//! Normalizer for Native Instruments Kontakt (`vstdata` / VST3 `ProcessorState`) blobs.
//!
//! Across untouched Live saves, Kontakt 6 and Kontakt 8 emit volatile session/timestamp blocks at
//! fixed offsets relative to its internal chunk markers:
//! - `[hsin + 12 .. hsin + 28)` (16 bytes) on every `hsin` chunk header,
//! - `[DSIN + 50 .. DSIN + 66)` and `[DSIN + 96 .. DSIN + 112)` (two 16-byte blocks) on the
//!   `DSIN` sub-chunk immediately following `DSINs` (`44 53 49 4e 73`),
//! - `[XnoK + 4 .. XnoK + 6)` (2 bytes) and `[XnoK + 142 .. XnoK + 158)` (16 bytes) on the
//!   trailing Kontakt footer (`6noK`, `7noK`, `8noK`, etc.).

use sha2::{Digest, Sha256};

use super::{
    BlobContext, BlobNormalizer, PlistHashAction, PlistValueKind, decode_base64, hash_plist_with,
};

const HSIN: &[u8; 4] = b"hsin";
const DSIN: &[u8; 4] = b"DSIN";
const DSIN_S: &[u8; 5] = b"DSINs";
const FOUR_KIN: &[u8; 4] = b"4KIN";

pub(super) struct KontaktNormalizer;

impl BlobNormalizer for KontaktNormalizer {
    fn normalize(&self, ctx: &BlobContext<'_>) -> Option<[u8; 32]> {
        if let Some(entries) = ctx.plist {
            let mut normalized_any = false;
            let mut digests: Vec<Option<[u8; 32]>> = Vec::with_capacity(entries.len());
            for entry in entries {
                if entry.kind == PlistValueKind::Data
                    && entry.key == "vstdata"
                    && let Some(mut bytes) = decode_base64(&entry.value)
                    && is_kontakt_payload(&bytes)
                {
                    mask_kontakt_volatile(&mut bytes);
                    let mut hasher = Sha256::new();
                    hasher.update(b"dit:blob:kontakt:v1");
                    hasher.update(&bytes);
                    digests.push(Some(hasher.finalize().into()));
                    normalized_any = true;
                } else {
                    digests.push(None);
                }
            }
            if !normalized_any {
                return None;
            }
            let mut iter = digests.into_iter();
            return Some(hash_plist_with(
                b"dit:blob:kontakt_plist:v1",
                entries,
                |_| match iter.next().flatten() {
                    Some(digest) => PlistHashAction::ReplaceDigest(digest),
                    None => PlistHashAction::KeepRaw,
                },
            ));
        }

        if is_kontakt_payload(ctx.decoded) {
            let mut bytes = ctx.decoded.to_vec();
            mask_kontakt_volatile(&mut bytes);
            let mut hasher = Sha256::new();
            hasher.update(b"dit:blob:kontakt:v1");
            hasher.update(&bytes);
            return Some(hasher.finalize().into());
        }

        None
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_xnok(slice: &[u8]) -> bool {
    slice.len() >= 4 && slice[0].is_ascii_digit() && &slice[1..4] == b"noK"
}

fn is_kontakt_payload(bytes: &[u8]) -> bool {
    contains_bytes(bytes, HSIN)
        && (contains_bytes(bytes, DSIN)
            || contains_bytes(bytes, FOUR_KIN)
            || bytes.windows(4).any(is_xnok))
}

fn zero_range(bytes: &mut [u8], start: usize, end: usize) {
    if end <= bytes.len() && start <= end {
        bytes[start..end].fill(0);
    }
}

fn mask_kontakt_volatile(bytes: &mut [u8]) {
    // 1. Every `hsin` chunk carries a 16-byte volatile block at +12..+28.
    let mut i = 0;
    while i + 28 <= bytes.len() {
        if &bytes[i..i + 4] == HSIN {
            zero_range(bytes, i + 12, i + 28);
            i += 28;
        } else {
            i += 1;
        }
    }

    // 2. The `DSIN` sub-chunk at +20 after `DSINs` carries two 16-byte volatile blocks (+50..+66, +96..+112).
    let mut j = 0;
    while j + 24 <= bytes.len() {
        if &bytes[j..j + 5] == DSIN_S && &bytes[j + 20..j + 24] == DSIN {
            let dsin = j + 20;
            zero_range(bytes, dsin + 50, dsin + 66);
            zero_range(bytes, dsin + 96, dsin + 112);
            j = dsin + 4;
        } else {
            j += 1;
        }
    }

    // 3. The trailing `XnoK` footer carries volatile bytes at +4..+6 and +142..+158.
    if let Some(xnok) = bytes.windows(4).rposition(is_xnok) {
        zero_range(bytes, xnok + 4, xnok + 6);
        zero_range(bytes, xnok + 142, xnok + 158);
    }
}

#[cfg(test)]
mod tests {
    use crate::blob_norm::{blob_diff_digest, encode_base64, encode_hex_blob};

    fn make_kontakt_payload(stamp: u8, patch_byte: u8) -> Vec<u8> {
        let mut buf = vec![0u8; 512];
        // hsin chunk at offset 12
        buf[12..16].copy_from_slice(b"hsin");
        buf[24..40].fill(stamp);
        // DSINs at offset 100 followed by DSIN at 120
        buf[100..105].copy_from_slice(b"DSINs");
        buf[120..124].copy_from_slice(b"DSIN");
        buf[170..186].fill(stamp); // DSIN + 50..66
        buf[216..232].fill(stamp); // DSIN + 96..112
        // Patch parameter byte outside volatile ranges
        buf[260] = patch_byte;
        // 8noK footer at offset 300
        buf[300..304].copy_from_slice(b"8noK");
        buf[304..306].fill(stamp);
        buf[442..458].fill(stamp);
        buf
    }

    fn au_plist(vstdata: &[u8]) -> Vec<u8> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <plist version=\"1.0\"><dict>\
             <key>vstdata</key><data>{}</data>\
             <key>name</key><string>Kontakt 8</string>\
             </dict></plist>",
            encode_base64(vstdata)
        );
        encode_hex_blob(xml.as_bytes())
    }

    #[test]
    fn kontakt_volatile_blocks_normalize_identically() {
        let a = au_plist(&make_kontakt_payload(0x11, 0x42));
        let b = au_plist(&make_kontakt_payload(0x99, 0x42));
        assert_ne!(a, b);
        assert_eq!(
            blob_diff_digest(Some("Buffer"), &a),
            blob_diff_digest(Some("Buffer"), &b)
        );
    }

    #[test]
    fn kontakt_real_patch_change_changes_digest() {
        let a = au_plist(&make_kontakt_payload(0x11, 0x42));
        let b = au_plist(&make_kontakt_payload(0x11, 0x43));
        assert_ne!(
            blob_diff_digest(Some("Buffer"), &a),
            blob_diff_digest(Some("Buffer"), &b)
        );
    }
}
