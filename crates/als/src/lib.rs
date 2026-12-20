//! Streaming gzip + XML parser and typed IR for Ableton Live Set (`.als`) files.
//!
//! Owns:
//! - Live-compatible gzip framing and streaming decompression ([`gzip`], behind the `gzip` feature)
//! - Reusable zero-DOM streaming XML walker primitives ([`xml`])
//! - Live 10–13 schema dialect tables: 70-colour palette, packed time signatures, scale names, and
//!   built-in device display names ([`schema`])
//! - Complete typed [`ir::AlsSet`] intermediate representation and Pass-2 `PointeeId` resolution
//! - Read-only dry-run [`report::CoverageReport`]
//!
//! Deliberately does **not** own `dit-core` or `trace-core` domain translation, filesystem sample
//! search, or audio plugin scanning.

pub mod error;
pub mod gzip;
pub mod ir;
pub mod parser;
pub mod report;
pub mod schema;
pub mod xml;

use std::io::BufRead;

pub use error::AlsError;
pub use ir::AlsSet;
pub use report::{CoverageReport, summarize};

/// Streams an uncompressed `.als` XML document from any [`BufRead`] source into a typed [`AlsSet`].
pub fn parse_reader<R: BufRead>(reader: R) -> Result<AlsSet, AlsError> {
    parser::parse_reader(reader)
}

/// Parses an `.als` payload from memory (auto-detecting gzip vs plain XML).
///
/// When gzipped (requires the `gzip` feature), decompresses directly through a streaming
/// [`gzip::GzipDecoder`] into the XML parser without materializing the entire decompressed XML.
pub fn parse_bytes(bytes: &[u8]) -> Result<AlsSet, AlsError> {
    if bytes.is_empty() {
        return Err(AlsError::Corrupt("empty file".to_string()));
    }
    if bytes.starts_with(&gzip::GZIP_MAGIC) {
        #[cfg(feature = "gzip")]
        {
            let decoder = gzip::GzipDecoder::new(bytes)?;
            let buf_reader = std::io::BufReader::with_capacity(64 * 1024, decoder);
            return parser::parse_reader(buf_reader);
        }
        #[cfg(not(feature = "gzip"))]
        {
            return Err(AlsError::Unsupported(
                "gzip feature is disabled".to_string(),
            ));
        }
    }
    if !gzip::looks_like_xml(bytes) {
        return Err(AlsError::Corrupt(
            "file is neither gzip nor Ableton XML".to_string(),
        ));
    }
    parser::parse_reader(bytes)
}

/// Opens an `.als` file on disk and streams it directly through gzip (if compressed) and XML
/// parsing into a typed [`AlsSet`].
#[cfg(feature = "gzip")]
pub fn parse_file(path: &std::path::Path) -> Result<AlsSet, AlsError> {
    use std::fs::File;
    use std::io::{BufReader, Read, Seek, SeekFrom};

    let mut file = File::open(path)?;
    let mut header = [0u8; 2];
    let n = file.read(&mut header)?;
    if n == 0 {
        return Err(AlsError::Corrupt("empty file".to_string()));
    }
    file.seek(SeekFrom::Start(0))?;

    if n == 2 && header == gzip::GZIP_MAGIC {
        let decoder = gzip::GzipDecoder::new(file)?;
        let buf_reader = BufReader::with_capacity(64 * 1024, decoder);
        parser::parse_reader(buf_reader)
    } else {
        let buf_reader = BufReader::with_capacity(64 * 1024, file);
        parser::parse_reader(buf_reader)
    }
}
