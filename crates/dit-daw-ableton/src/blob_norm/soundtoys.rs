//! Normalizer for Soundtoys AU plugin plists (PhaseMistress, Little AlterBoy, etc.).
//!
//! Soundtoys AU plists store the plugin's AU parameter block in `<key>data</key>` alongside an
//! ASCII-encoded `<key>soundtoys-data</key>` string whose trailing session/checksum bytes churn
//! even on untouched saves. When a non-empty `<key>data</key>` block is present, we hash all
//! plist entries except `soundtoys-data`.

use super::{BlobContext, BlobNormalizer, PlistHashAction, PlistValueKind, hash_plist_with};

pub(super) struct SoundtoysNormalizer;

impl BlobNormalizer for SoundtoysNormalizer {
    fn normalize(&self, ctx: &BlobContext<'_>) -> Option<[u8; 32]> {
        let entries = ctx.plist?;
        let has_soundtoys = entries.iter().any(|e| e.key == "soundtoys-data");
        let has_non_empty_data = entries.iter().any(|e| {
            e.key == "data"
                && e.kind == PlistValueKind::Data
                && e.value.iter().any(|b| !b.is_ascii_whitespace())
        });
        if !has_soundtoys || !has_non_empty_data {
            return None;
        }
        Some(hash_plist_with(
            b"dit:blob:soundtoys:v1",
            entries,
            |entry| {
                if entry.key == "soundtoys-data" {
                    PlistHashAction::Skip
                } else {
                    PlistHashAction::KeepRaw
                }
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::blob_norm::{blob_diff_digest, encode_base64, encode_hex_blob};

    fn make_soundtoys_plist(data: &[u8], soundtoys_data: &str) -> Vec<u8> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <plist version=\"1.0\"><dict>\
             <key>data</key><data>{}</data>\
             <key>name</key><string>PhaseMistress</string>\
             <key>soundtoys-data</key><string>{soundtoys_data}</string>\
             </dict></plist>",
            encode_base64(data)
        );
        encode_hex_blob(xml.as_bytes())
    }

    #[test]
    fn soundtoys_data_churn_with_identical_params_normalizes_identically() {
        let a = make_soundtoys_plist(b"\x00\x01\x02\x03", "WIDGET = PhaseMistress; PRESET =AAAA;");
        let b = make_soundtoys_plist(b"\x00\x01\x02\x03", "WIDGET = PhaseMistress; PRESET =BBBB;");
        assert_eq!(
            blob_diff_digest(Some("Buffer"), &a),
            blob_diff_digest(Some("Buffer"), &b)
        );
    }

    #[test]
    fn soundtoys_param_data_change_changes_digest() {
        let a = make_soundtoys_plist(b"\x00\x01\x02\x03", "WIDGET = PhaseMistress; PRESET =AAAA;");
        let b = make_soundtoys_plist(b"\x00\x01\x02\x04", "WIDGET = PhaseMistress; PRESET =AAAA;");
        assert_ne!(
            blob_diff_digest(Some("Buffer"), &a),
            blob_diff_digest(Some("Buffer"), &b)
        );
    }
}
