//! Gzip framing and streaming zlib decompression for Ableton Live Set (`.als`) files.
//!
//! Owns both whole-buffer [`decode`]/[`encode`] (preserving Ableton Live's exact level-6,
//! memLevel-9 raw deflate encoding) and a streaming [`GzipDecoder`] implementing [`std::io::Read`]
//! so multi-dozen-megabyte sets parse in bounded memory without materializing the full XML.
//!
//! Without the `gzip` feature (such as `wasm32-unknown-unknown` builds), gzip decoding and
//! encoding return [`AlsError::Unsupported`].

use crate::error::AlsError;

#[cfg(feature = "gzip")]
use std::ffi::c_int;
#[cfg(feature = "gzip")]
use std::io::{self, Read};
#[cfg(feature = "gzip")]
use std::mem::MaybeUninit;

#[cfg(feature = "gzip")]
use libz_sys::{
    Bytef, Z_BUF_ERROR, Z_DATA_ERROR, Z_DEFAULT_STRATEGY, Z_DEFLATED, Z_FINISH, Z_NO_FLUSH, Z_OK,
    Z_STREAM_END, crc32, deflate, deflateEnd, deflateInit2_, inflate, inflateEnd, inflateInit2_,
    uInt, z_stream, zlibVersion,
};

/// Two-byte gzip magic header.
pub const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Maximum decompressed set XML size (512 MiB), guarding against gzip bombs.
pub const MAX_DECOMPRESSED_BYTES: usize = 512 * 1024 * 1024;

#[cfg(feature = "gzip")]
const GZIP_WINDOW_BITS: c_int = 15 + 16;

#[cfg(feature = "gzip")]
const RAW_WINDOW_BITS: c_int = -15;

#[cfg(feature = "gzip")]
const LEVEL: c_int = 6;

/// The memLevel Live's zlib runs at; zlib's default of 8 compresses to different bytes.
#[cfg(feature = "gzip")]
const MEM_LEVEL: c_int = 9;

/// The gzip header's OS byte for the platform the set is written on.
#[cfg(feature = "gzip")]
const OS: u8 = if cfg!(target_os = "macos") {
    19
} else if cfg!(target_os = "windows") {
    11
} else {
    3
};

#[cfg(feature = "gzip")]
const CHUNK: usize = 1 << 16;

#[cfg(feature = "gzip")]
const MAX_FEED: usize = uInt::MAX as usize;

#[cfg(feature = "gzip")]
const MAX_INITIAL_CAPACITY: usize = 64 * 1024 * 1024;

/// Returns whether a non-gzipped payload looks like an XML document rather than binary data.
pub fn looks_like_xml(file: &[u8]) -> bool {
    if file.contains(&0) {
        return false;
    }
    let trimmed = file
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(file)
        .trim_ascii_start();
    trimmed.starts_with(b"<?xml")
        || trimmed.starts_with(b"<!")
        || trimmed.starts_with(b"<Ableton")
        || (trimmed.starts_with(b"<") && trimmed.get(1).is_some_and(u8::is_ascii_alphabetic))
}

/// Gunzips a set payload, or passes it through unchanged when it is plain XML.
///
/// Rejects empty inputs, non-XML binary payloads, truncated or corrupt gzip members, trailing
/// bytes after the gzip member, and payloads decompressing past [`MAX_DECOMPRESSED_BYTES`].
#[cfg(feature = "gzip")]
pub fn decode(file: &[u8]) -> Result<Vec<u8>, AlsError> {
    if file.is_empty() {
        return Err(AlsError::Corrupt("empty file".to_string()));
    }
    if !file.starts_with(&GZIP_MAGIC) {
        if !looks_like_xml(file) {
            return Err(AlsError::Corrupt(
                "file is neither gzip nor Ableton XML".to_string(),
            ));
        }
        return Ok(file.to_vec());
    }
    inflate_gzip_limited(file, MAX_DECOMPRESSED_BYTES)
}

/// Gzips an XML document using Ableton Live's exact header and zlib settings (level 6, memLevel 9).
#[cfg(feature = "gzip")]
pub fn encode(doc: &[u8]) -> Result<Vec<u8>, AlsError> {
    let mut file = Vec::with_capacity(doc.len() / 4 + 18);
    file.extend_from_slice(&GZIP_MAGIC);
    file.extend_from_slice(&[8, 0, 0, 0, 0, 0, 0, OS]);
    let crc = deflate_raw(doc, &mut file)?;
    file.extend_from_slice(&crc.to_le_bytes());
    file.extend_from_slice(&(doc.len() as u32).to_le_bytes());
    Ok(file)
}

/// Streaming gzip decompressor backed by `libz-sys`, enforcing [`MAX_DECOMPRESSED_BYTES`].
#[cfg(feature = "gzip")]
pub struct GzipDecoder<R> {
    inner: R,
    stream: Box<z_stream>,
    in_buf: Vec<u8>,
    in_pos: usize,
    in_len: usize,
    total_out: usize,
    max_bytes: usize,
    finished: bool,
}

#[cfg(feature = "gzip")]
impl<R: std::fmt::Debug> std::fmt::Debug for GzipDecoder<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GzipDecoder")
            .field("inner", &self.inner)
            .field("total_out", &self.total_out)
            .field("max_bytes", &self.max_bytes)
            .field("finished", &self.finished)
            .finish()
    }
}

#[cfg(feature = "gzip")]
impl<R: Read> GzipDecoder<R> {
    /// Creates a new streaming gzip decoder capped at [`MAX_DECOMPRESSED_BYTES`].
    pub fn new(inner: R) -> Result<Self, AlsError> {
        Self::with_limit(inner, MAX_DECOMPRESSED_BYTES)
    }

    /// Creates a new streaming gzip decoder with an explicit decompressed size cap.
    pub fn with_limit(inner: R, max_bytes: usize) -> Result<Self, AlsError> {
        let mut stream = Box::new(MaybeUninit::<z_stream>::zeroed());
        // SAFETY: zlib interprets zeroed `zalloc`, `zfree`, and `opaque` as the default allocator,
        // and the struct size and version come from the linked `libz-sys`.
        let ret = unsafe {
            inflateInit2_(
                stream.as_mut_ptr(),
                GZIP_WINDOW_BITS,
                zlibVersion(),
                size_of::<z_stream>() as c_int,
            )
        };
        if ret != Z_OK {
            return Err(AlsError::Corrupt(format!(
                "zlib refused to start inflating ({ret})"
            )));
        }
        // SAFETY: `inflateInit2_` succeeded, initializing every field in the heap-pinned `Box`.
        let stream = unsafe { Box::from_raw(Box::into_raw(stream).cast::<z_stream>()) };
        Ok(Self {
            inner,
            stream,
            in_buf: vec![0u8; CHUNK],
            in_pos: 0,
            in_len: 0,
            total_out: 0,
            max_bytes,
            finished: false,
        })
    }
}

#[cfg(feature = "gzip")]
impl<R> Drop for GzipDecoder<R> {
    fn drop(&mut self) {
        // SAFETY: `self.stream` was initialized by `inflateInit2_` and is ended exactly once.
        unsafe {
            inflateEnd(self.stream.as_mut());
        }
    }
}

#[cfg(feature = "gzip")]
impl<R: Read> Read for GzipDecoder<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.finished || out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.in_pos == self.in_len {
                self.in_pos = 0;
                self.in_len = self.inner.read(&mut self.in_buf)?;
            }
            let avail = &self.in_buf[self.in_pos..self.in_len];
            let feed_len = avail.len().min(MAX_FEED);
            let out_len = out.len().min(MAX_FEED);

            self.stream.next_in = avail.as_ptr() as *mut Bytef;
            self.stream.avail_in = feed_len as uInt;
            self.stream.next_out = out.as_mut_ptr();
            self.stream.avail_out = out_len as uInt;

            // SAFETY: `next_in` points into `self.in_buf` and `next_out` points into `out` for
            // their respective lengths across this call; zlib only reads through `next_in`.
            let ret = unsafe { inflate(self.stream.as_mut(), Z_NO_FLUSH) };

            let consumed = feed_len - self.stream.avail_in as usize;
            let produced = out_len - self.stream.avail_out as usize;
            self.in_pos += consumed;

            self.total_out = self.total_out.saturating_add(produced);
            if self.total_out > self.max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "decompressed set exceeds maximum size of {} bytes",
                        self.max_bytes
                    ),
                ));
            }

            match ret {
                Z_OK => {
                    if produced > 0 {
                        return Ok(produced);
                    }
                    if consumed == 0 && self.in_len == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the gzip ends early",
                        ));
                    }
                }
                Z_STREAM_END => {
                    self.finished = true;
                    let has_trailing = if self.in_pos < self.in_len {
                        true
                    } else {
                        let mut probe = [0u8; 1];
                        self.inner.read(&mut probe)? > 0
                    };
                    if has_trailing {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "bytes follow the gzip member",
                        ));
                    }
                    return Ok(produced);
                }
                Z_BUF_ERROR => {
                    if self.in_len == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the gzip ends early",
                        ));
                    }
                    if produced > 0 {
                        return Ok(produced);
                    }
                }
                Z_DATA_ERROR => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the gzip's data or checksum is invalid",
                    ));
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("zlib failed to inflate ({ret})"),
                    ));
                }
            }
        }
    }
}

#[cfg(feature = "gzip")]
fn inflate_gzip_limited(file: &[u8], max_bytes: usize) -> Result<Vec<u8>, AlsError> {
    let mut stream = MaybeUninit::<z_stream>::zeroed();
    // SAFETY: zlib reads a zeroed `zalloc`, `zfree` and `opaque` as "use the default allocator",
    // and the version and size passed are libz-sys's own, so the struct layout matches.
    let ret = unsafe {
        inflateInit2_(
            stream.as_mut_ptr(),
            GZIP_WINDOW_BITS,
            zlibVersion(),
            size_of::<z_stream>() as c_int,
        )
    };
    if ret != Z_OK {
        return Err(AlsError::Corrupt(format!(
            "zlib refused to start inflating ({ret})"
        )));
    }
    // SAFETY: a successful init initialized every field; the stream stays in this stack frame.
    let stream = unsafe { stream.assume_init_mut() };
    let initial = file
        .len()
        .saturating_mul(8)
        .min(max_bytes)
        .min(MAX_INITIAL_CAPACITY);
    let mut doc = Vec::with_capacity(initial);
    let mut buf = vec![0u8; CHUNK];
    let mut input = file;
    let result = loop {
        if stream.avail_in == 0 {
            let (next, rest) = input.split_at(input.len().min(MAX_FEED));
            stream.next_in = next.as_ptr() as *mut Bytef;
            stream.avail_in = next.len() as uInt;
            input = rest;
        }
        stream.next_out = buf.as_mut_ptr();
        stream.avail_out = CHUNK as uInt;
        // SAFETY: `next_in` and `next_out` point into `file` and `buf` for `avail_in` and
        // `avail_out` bytes, both alive across the call, and zlib only reads through `next_in`.
        let ret = unsafe { inflate(stream, Z_NO_FLUSH) };
        let produced = CHUNK - stream.avail_out as usize;
        if doc.len().saturating_add(produced) > max_bytes {
            break Err(AlsError::Corrupt(format!(
                "decompressed set exceeds maximum size of {max_bytes} bytes"
            )));
        }
        doc.extend_from_slice(&buf[..produced]);
        match ret {
            Z_OK => {}
            Z_STREAM_END if stream.avail_in == 0 && input.is_empty() => break Ok(doc),
            Z_STREAM_END => {
                break Err(AlsError::Corrupt(
                    "bytes follow the gzip member".to_string(),
                ));
            }
            Z_BUF_ERROR => break Err(AlsError::Corrupt("the gzip ends early".to_string())),
            Z_DATA_ERROR => {
                break Err(AlsError::Corrupt(
                    "the gzip's data or checksum is invalid".to_string(),
                ));
            }
            _ => {
                break Err(AlsError::Corrupt(format!("zlib failed to inflate ({ret})")));
            }
        }
    };
    // SAFETY: the stream was initialised above and is ended exactly once.
    unsafe { inflateEnd(stream) };
    result
}

/// Appends `doc` to `out` as one raw deflate stream, and returns `doc`'s CRC32.
#[cfg(feature = "gzip")]
fn deflate_raw(doc: &[u8], out: &mut Vec<u8>) -> Result<u32, AlsError> {
    let mut stream = MaybeUninit::<z_stream>::zeroed();
    // SAFETY: zeroed allocator means zlib's default and the version/size come from libz-sys.
    let ret = unsafe {
        deflateInit2_(
            stream.as_mut_ptr(),
            LEVEL,
            Z_DEFLATED,
            RAW_WINDOW_BITS,
            MEM_LEVEL,
            Z_DEFAULT_STRATEGY,
            zlibVersion(),
            size_of::<z_stream>() as c_int,
        )
    };
    if ret != Z_OK {
        return Err(AlsError::Corrupt(format!(
            "zlib refused to start deflating ({ret})"
        )));
    }
    // SAFETY: a successful init leaves every field valid and the stream stays in this frame.
    let stream = unsafe { stream.assume_init_mut() };
    let mut buf = vec![0u8; CHUNK];
    let mut input = doc;
    let mut crc = 0;
    let result = loop {
        if stream.avail_in == 0 {
            let (next, rest) = input.split_at(input.len().min(MAX_FEED));
            // SAFETY: `next` is valid for `next.len()` bytes, which fits in a `uInt`.
            crc = unsafe { crc32(crc, next.as_ptr(), next.len() as uInt) };
            stream.next_in = next.as_ptr() as *mut Bytef;
            stream.avail_in = next.len() as uInt;
            input = rest;
        }
        stream.next_out = buf.as_mut_ptr();
        stream.avail_out = CHUNK as uInt;
        let flush = if input.is_empty() {
            Z_FINISH
        } else {
            Z_NO_FLUSH
        };
        // SAFETY: both pointers are valid for their lengths across the call.
        let ret = unsafe { deflate(stream, flush) };
        out.extend_from_slice(&buf[..CHUNK - stream.avail_out as usize]);
        match ret {
            Z_OK => {}
            Z_STREAM_END => break Ok(u32::try_from(crc).unwrap_or_default()),
            _ => break Err(AlsError::Corrupt(format!("zlib failed to deflate ({ret})"))),
        }
    };
    // SAFETY: the stream was initialised above and is ended exactly once.
    unsafe { deflateEnd(stream) };
    result
}

#[cfg(not(feature = "gzip"))]
pub fn decode(_file: &[u8]) -> Result<Vec<u8>, AlsError> {
    Err(AlsError::Unsupported(
        "gzip feature is disabled".to_string(),
    ))
}

#[cfg(not(feature = "gzip"))]
pub fn encode(_doc: &[u8]) -> Result<Vec<u8>, AlsError> {
    Err(AlsError::Unsupported(
        "gzip feature is disabled".to_string(),
    ))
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
                matches!(decode(&bad), Err(AlsError::Corrupt(_))),
                "payload should be rejected as corrupt"
            );
        }
    }

    #[test]
    fn inflate_gzip_rejects_payloads_over_decompressed_size_cap() {
        let bomb_body = vec![b'A'; 256 * 1024];
        let compressed = encode(&bomb_body).unwrap();
        assert!(matches!(
            inflate_gzip_limited(&compressed, 64 * 1024),
            Err(AlsError::Corrupt(_))
        ));
        assert_eq!(
            inflate_gzip_limited(&compressed, bomb_body.len()).unwrap(),
            bomb_body
        );
    }

    #[test]
    fn streaming_decoder_matches_whole_buffer_decode_and_enforces_cap() {
        let body = b"<Ableton><LiveSet>".repeat(5000);
        let compressed = encode(&body).unwrap();

        let mut reader = GzipDecoder::new(compressed.as_slice()).unwrap();
        let mut streamed = Vec::new();
        reader.read_to_end(&mut streamed).unwrap();
        assert_eq!(streamed, body);

        let mut capped = GzipDecoder::with_limit(compressed.as_slice(), 1024).unwrap();
        let mut out = Vec::new();
        assert!(capped.read_to_end(&mut out).is_err());
    }
}
