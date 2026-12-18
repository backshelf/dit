//! Normalizer for Xfer Records `XferJson` plugin state (Serum 2 / Serum 2 FX).
//!
//! Serum 2 writes an `XferJson` header containing a JSON object (with an MD5 `"hash"` over the
//! compressed stream) followed by a zstd-compressed CBOR payload. On every Live save, live
//! running LFO phase (`lfophasor`, a CBOR float32 under `FXChorus`) changes, which perturbs
//! both the `"hash"` field and the entire zstd stream.

#[cfg(feature = "zstd")]
use sha2::{Digest, Sha256};

#[cfg(feature = "zstd")]
use super::update_len_prefixed;
use super::{
    BlobContext, BlobNormalizer, PlistHashAction, PlistValueKind, decode_base64, hash_plist_with,
};

const XFER_MAGIC: &[u8] = b"XferJson";
#[cfg(feature = "zstd")]
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
/// Cap decompressed plugin state at 64 MiB so corrupt frames cannot exhaust memory.
#[cfg(feature = "zstd")]
const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// CBOR text string `"lfophasor"` (`0x69` = major type 3, length 9).
#[cfg(feature = "zstd")]
const CBOR_LFOPHASOR_KEY: &[u8] = b"\x69lfophasor";

pub(super) struct XferNormalizer;

impl BlobNormalizer for XferNormalizer {
    fn normalize(&self, ctx: &BlobContext<'_>) -> Option<[u8; 32]> {
        if let Some(entries) = ctx.plist {
            let mut normalized_any = false;
            let mut digests: Vec<Option<[u8; 32]>> = Vec::with_capacity(entries.len());
            for entry in entries {
                if entry.kind == PlistValueKind::Data
                    && entry.key == "Processor State"
                    && let Some(bytes) = decode_base64(&entry.value)
                    && bytes.starts_with(XFER_MAGIC)
                {
                    let digest = normalize_xfer_payload(&bytes)?;
                    digests.push(Some(digest));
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
                b"dit:blob:xfer_plist:v1",
                entries,
                |_| match iter.next().flatten() {
                    Some(digest) => PlistHashAction::ReplaceDigest(digest),
                    None => PlistHashAction::KeepRaw,
                },
            ));
        }

        ctx.decoded
            .starts_with(XFER_MAGIC)
            .then(|| normalize_xfer_payload(ctx.decoded))
            .flatten()
    }
}

#[cfg(not(feature = "zstd"))]
fn normalize_xfer_payload(_payload: &[u8]) -> Option<[u8; 32]> {
    None
}

#[cfg(feature = "zstd")]
fn normalize_xfer_payload(payload: &[u8]) -> Option<[u8; 32]> {
    if !payload.starts_with(XFER_MAGIC) {
        return None;
    }
    let zstd_pos = payload
        .windows(ZSTD_MAGIC.len())
        .position(|w| w == ZSTD_MAGIC)?;
    let prefix = &payload[XFER_MAGIC.len()..zstd_pos];
    let json_start = prefix.iter().position(|&b| b == b'{')?;
    let json_end = prefix.iter().rposition(|&b| b == b'}')?;
    if json_end < json_start {
        return None;
    }

    let mut header: serde_json::Value =
        serde_json::from_slice(&prefix[json_start..=json_end]).ok()?;
    let obj = header.as_object_mut()?;
    obj.remove("hash");

    // Decompress with a strict output cap to guard against malformed frames.
    let mut decoder = zstd::stream::read::Decoder::new(&payload[zstd_pos..]).ok()?;
    let mut decompressed = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = std::io::Read::read(&mut decoder, &mut chunk).ok()?;
        if n == 0 {
            break;
        }
        if decompressed.len() + n > MAX_DECOMPRESSED_BYTES {
            return None;
        }
        decompressed.extend_from_slice(&chunk[..n]);
    }

    mask_cbor_lfophasor(&mut decompressed);

    let mut hasher = Sha256::new();
    hasher.update(b"dit:blob:xfer:v1");
    let canonical_header = serde_json::to_vec(&header).ok()?;
    update_len_prefixed(&mut hasher, &canonical_header);
    update_len_prefixed(&mut hasher, &decompressed);
    Some(hasher.finalize().into())
}

/// Zeros CBOR float values immediately following the `"lfophasor"` key (`0x69 "lfophasor"`).
#[cfg(feature = "zstd")]
fn mask_cbor_lfophasor(bytes: &mut [u8]) {
    let key_len = CBOR_LFOPHASOR_KEY.len();
    let mut i = 0;
    while i + key_len < bytes.len() {
        if &bytes[i..i + key_len] == CBOR_LFOPHASOR_KEY {
            let val_pos = i + key_len;
            let width = match bytes[val_pos] {
                0xf9 => 2, // IEEE 754 float16
                0xfa => 4, // IEEE 754 float32
                0xfb => 8, // IEEE 754 float64
                _ => 0,
            };
            if width > 0 && val_pos + 1 + width <= bytes.len() {
                bytes[val_pos + 1..val_pos + 1 + width].fill(0);
                i = val_pos + 1 + width;
                continue;
            }
        }
        i += 1;
    }
}

#[cfg(all(test, feature = "zstd"))]
mod tests {
    use crate::blob_norm::{blob_diff_digest, encode_base64, encode_hex_blob};

    fn make_xfer_blob(hash: &str, lfo_phase: f32, cutoff: f32) -> Vec<u8> {
        let mut cbor = Vec::new();
        // Map with lfophasor (volatile) and cutoff (real parameter)
        cbor.push(0xa2);
        cbor.extend_from_slice(b"\x69lfophasor");
        cbor.push(0xfa);
        cbor.extend_from_slice(&lfo_phase.to_be_bytes());
        cbor.extend_from_slice(b"\x66cutoff");
        cbor.push(0xfa);
        cbor.extend_from_slice(&cutoff.to_be_bytes());

        let compressed = zstd::bulk::compress(&cbor, 3).unwrap();
        let header = format!(
            r#"{{"component":"processor","hash":"{hash}","product":"Serum2FX","version":11.0}}"#
        );
        let mut out = Vec::new();
        out.extend_from_slice(b"XferJson");
        out.extend_from_slice(&(header.len() as u64).to_le_bytes());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
        out.extend_from_slice(&compressed);
        out
    }

    fn au_plist(proc_state: &[u8]) -> Vec<u8> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <plist version=\"1.0\"><dict>\
             <key>Processor State</key><data>{}</data>\
             <key>name</key><string>Serum 2 FX</string>\
             </dict></plist>",
            encode_base64(proc_state)
        );
        encode_hex_blob(xml.as_bytes())
    }

    #[test]
    fn xfer_lfophasor_and_header_hash_churn_normalize_identically() {
        let a = au_plist(&make_xfer_blob("1111111111111111", 0.6449, 0.5));
        let b = au_plist(&make_xfer_blob("2222222222222222", 0.3542, 0.5));
        assert_ne!(a, b);
        assert_eq!(
            blob_diff_digest(Some("Buffer"), &a),
            blob_diff_digest(Some("Buffer"), &b)
        );
    }

    #[test]
    fn xfer_real_parameter_change_changes_digest() {
        let a = au_plist(&make_xfer_blob("1111111111111111", 0.6449, 0.5));
        let b = au_plist(&make_xfer_blob("2222222222222222", 0.6449, 0.75));
        assert_ne!(
            blob_diff_digest(Some("Buffer"), &a),
            blob_diff_digest(Some("Buffer"), &b)
        );
    }

    #[test]
    fn xfer_vst3_raw_processor_state_normalizes_identically() {
        let a = encode_hex_blob(&make_xfer_blob("aaaa", 0.1, 0.25));
        let b = encode_hex_blob(&make_xfer_blob("bbbb", 0.9, 0.25));
        assert_eq!(
            blob_diff_digest(Some("ProcessorState"), &a),
            blob_diff_digest(Some("ProcessorState"), &b)
        );
    }
}
