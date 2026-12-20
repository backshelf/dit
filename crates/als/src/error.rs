//! Error types for Ableton Live Set (`.als`) decoding and parsing.
//!
//! Owns [`AlsError`], intentionally free of any `dit-core` or `trace-core` dependencies.

use std::io;

use thiserror::Error;

/// Errors returned while decoding, decompressing, or parsing an Ableton Live Set.
#[derive(Debug, Error)]
pub enum AlsError {
    /// Underlying filesystem or stream I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// Corrupt gzip wrapper, size-limit violation, or non-XML binary payload.
    #[error("corrupt .als payload: {0}")]
    Corrupt(String),

    /// Malformed XML syntax, unclosed tags, or missing root document.
    #[error("malformed .als XML: {0}")]
    Malformed(String),

    /// Operation requires an optional crate feature (such as `gzip`) that is disabled.
    #[error("unsupported operation: {0}")]
    Unsupported(String),
}
