//! VST3 `<ControllerState>` normalizer.
//!
//! In VST3's architecture, audio DSP state lives in `<ProcessorState>` (`IComponent::getState()`),
//! while `<ControllerState>` holds editor/UI state (`IEditController::getState()`) — e.g. FabFilter
//! Pro-Q 4 embeds Ableton's auto-numbered track title (`13-Serum 2` -> `14-Serum 2`) inside
//! `<ControllerState>` whenever an earlier track is inserted.

use sha2::{Digest, Sha256};

use super::{BlobContext, BlobNormalizer};

pub(super) struct Vst3ControllerNormalizer;

impl BlobNormalizer for Vst3ControllerNormalizer {
    fn normalize(&self, ctx: &BlobContext<'_>) -> Option<[u8; 32]> {
        (ctx.tag == Some("ControllerState"))
            .then(|| Sha256::digest(b"dit:blob:ignored:ControllerState").into())
    }
}

#[cfg(test)]
mod tests {
    use crate::blob_norm::{blob_diff_digest, encode_hex_blob};

    #[test]
    fn vst3_controller_state_normalizes_to_constant_digest() {
        let a = encode_hex_blob(b"FQ4p\x00\x00Default Setting\x0013-Serum 2");
        let b = encode_hex_blob(b"FQ4p\x00\x00Default Setting\x0014-Serum 2 (2)");
        assert_eq!(
            blob_diff_digest(Some("ControllerState"), &a),
            blob_diff_digest(Some("ControllerState"), &b)
        );
    }

    #[test]
    fn vst3_processor_state_is_not_ignored() {
        let a = encode_hex_blob(b"FQ4p\x00\x00band1=120");
        let b = encode_hex_blob(b"FQ4p\x00\x00band1=240");
        assert_ne!(
            blob_diff_digest(Some("ProcessorState"), &a),
            blob_diff_digest(Some("ProcessorState"), &b)
        );
    }
}
