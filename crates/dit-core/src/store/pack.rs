//! The binary record layout of a dit object pack:
//!
//! ```text
//! pack   = record*
//! record = [u8; 32] object id ‖ u8 kind ‖ u32 payload_len (LE) ‖ payload
//! ```
//!
//! Used identically for wire packs (where `payload` is the zstd-compressed stored
//! frame of `kind byte ‖ body`) and in-memory packs (where `payload` is the
//! uncompressed body). Compiles without the `store` feature so `dit-wasm` and
//! `dit-core`'s remote pusher share one format definition.

use super::{ObjectId, ObjectKind, StoreError};

const ID_LEN: usize = 32;

/// Byte length of one pack record header: `[id 32][kind u8][payload_len u32 LE]`.
pub const PACK_HEADER_LEN: usize = ID_LEN + 1 + 4;

/// A decoded pack record header with its raw kind byte preserved alongside
/// whether that byte names a known [`ObjectKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawPackHeader {
    pub id: ObjectId,
    pub kind_byte: u8,
    pub kind: Option<ObjectKind>,
    pub payload_len: u32,
}

/// Encodes one pack record header: `[id 32][kind u8][payload_len u32 LE]`.
pub fn encode_pack_header(
    id: &ObjectId,
    kind: ObjectKind,
    payload_len: u32,
) -> [u8; PACK_HEADER_LEN] {
    let mut header = [0u8; PACK_HEADER_LEN];
    header[..ID_LEN].copy_from_slice(id.as_bytes());
    header[ID_LEN] = kind.as_byte();
    header[ID_LEN + 1..].copy_from_slice(&payload_len.to_le_bytes());
    header
}

/// Appends one complete pack record (`[id 32][kind u8][payload_len u32 LE][payload]`)
/// to `out`. Fails with [`StoreError::Malformed`] if `payload.len()` exceeds `u32::MAX`.
pub fn encode_pack_record(
    id: &ObjectId,
    kind: ObjectKind,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), StoreError> {
    let len = u32::try_from(payload.len())
        .map_err(|_| StoreError::Malformed(format!("pack record {id} exceeds u32 length")))?;
    out.reserve(PACK_HEADER_LEN + payload.len());
    out.extend_from_slice(&encode_pack_header(id, kind, len));
    out.extend_from_slice(payload);
    Ok(())
}

/// Decodes a 37-byte pack record header without rejecting an unknown kind byte,
/// so streaming hub endpoints can inspect the declared length and report
/// kind-specific errors.
pub fn decode_pack_header_raw(bytes: &[u8]) -> Result<RawPackHeader, StoreError> {
    let header: &[u8; PACK_HEADER_LEN] = bytes.try_into().map_err(|_| {
        StoreError::Malformed(format!(
            "pack record header must be {PACK_HEADER_LEN} bytes, got {}",
            bytes.len()
        ))
    })?;
    let id = ObjectId::from_bytes(header[..ID_LEN].try_into().expect("32-byte id"));
    let kind_byte = header[ID_LEN];
    let payload_len = u32::from_le_bytes(header[ID_LEN + 1..].try_into().expect("4-byte len"));
    Ok(RawPackHeader {
        id,
        kind_byte,
        kind: ObjectKind::from_byte(kind_byte),
        payload_len,
    })
}

/// Decodes a 37-byte pack record header and rejects unknown kind bytes.
pub fn decode_pack_header(bytes: &[u8]) -> Result<(ObjectId, ObjectKind, u32), StoreError> {
    let raw = decode_pack_header_raw(bytes)?;
    let kind = raw.kind.ok_or_else(|| {
        StoreError::Malformed(format!(
            "pack record {} has unknown kind byte {}",
            raw.id, raw.kind_byte
        ))
    })?;
    Ok((raw.id, kind, raw.payload_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_record_round_trip() {
        let body = b"pack payload";
        let id = ObjectId::of(ObjectKind::Blob, body);
        let header = encode_pack_header(&id, ObjectKind::Blob, body.len() as u32);
        assert_eq!(header.len(), PACK_HEADER_LEN);
        assert_eq!(
            decode_pack_header(&header).unwrap(),
            (id, ObjectKind::Blob, body.len() as u32)
        );

        let mut buf = Vec::new();
        encode_pack_record(&id, ObjectKind::Blob, body, &mut buf).unwrap();
        assert_eq!(&buf[..PACK_HEADER_LEN], &header);
        assert_eq!(&buf[PACK_HEADER_LEN..], body);
    }

    #[test]
    fn decode_raw_preserves_unknown_kind_while_strict_rejects_it() {
        let id = ObjectId::of(ObjectKind::Blob, b"x");
        let mut header = encode_pack_header(&id, ObjectKind::Blob, 42);
        header[ID_LEN] = 6;

        let raw = decode_pack_header_raw(&header).unwrap();
        assert_eq!(raw.id, id);
        assert_eq!(raw.kind_byte, 6);
        assert_eq!(raw.kind, None);
        assert_eq!(raw.payload_len, 42);

        assert!(matches!(
            decode_pack_header(&header),
            Err(StoreError::Malformed(_))
        ));
    }

    #[test]
    fn decode_rejects_wrong_length() {
        assert!(matches!(
            decode_pack_header_raw(&[0u8; PACK_HEADER_LEN - 1]),
            Err(StoreError::Malformed(_))
        ));
        assert!(matches!(
            decode_pack_header_raw(&[0u8; PACK_HEADER_LEN + 1]),
            Err(StoreError::Malformed(_))
        ));
    }
}
