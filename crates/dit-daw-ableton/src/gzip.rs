//! The gzip wrapper around a set's XML, delegating to [`als::gzip`] and translating [`als::AlsError`]
//! into [`dit_core::DawError`].

use als::AlsError;
use dit_core::DawError;

pub(crate) fn decode(file: &[u8]) -> Result<Vec<u8>, DawError> {
    als::gzip::decode(file).map_err(map_error)
}

pub(crate) fn encode(doc: &[u8]) -> Result<Vec<u8>, DawError> {
    als::gzip::encode(doc).map_err(map_error)
}

fn map_error(err: AlsError) -> DawError {
    match err {
        AlsError::Unsupported(_) => DawError::Unsupported,
        AlsError::Malformed(msg) => DawError::Malformed(msg),
        AlsError::Corrupt(msg) => DawError::Corrupt(msg),
        AlsError::Io(io_err) => DawError::Corrupt(io_err.to_string()),
    }
}

#[cfg(all(test, feature = "gzip"))]
mod tests {
    use super::*;

    #[test]
    fn decode_rejects_zero_filled_and_non_xml_payloads() {
        for bad in [
            vec![0u8; 4096],
            b"not xml at all".to_vec(),
            b"<Ableton>\0</Ableton>".to_vec(),
        ] {
            assert!(
                matches!(decode(&bad), Err(DawError::Corrupt(_))),
                "payload should be rejected as corrupt"
            );
        }
    }

    #[test]
    fn encode_and_decode_round_trip() {
        let doc = b"<?xml version=\"1.0\"?><Ableton><LiveSet/></Ableton>";
        let gz = encode(doc).unwrap();
        assert_eq!(decode(&gz).unwrap(), doc);
    }
}
