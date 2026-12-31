//! The export surface of `dit.wasm`. Every `#[unsafe(no_mangle)]` function in
//! the crate is here; the pack reader is ordinary Rust with native tests.
//!
//! The module follows the rules of `dsp.wasm`, so one loader style serves both:
//!
//! - Arguments and results are numbers. Names are `snake_case` and prefixed
//!   `dit_`.
//! - A DAW is a `u32` index into the registry, in registration order.
//! - Memory the host fills is allocated with `dit_alloc` and freed with
//!   `dit_free`. Ids are 32 bytes each.
//! - `dit_parse` and `dit_materialise` return a non-zero handle to a result the
//!   module owns, or 0 on failure with the reason in `dit_last_error()`. The
//!   result is read through `dit_result_ptr` / `dit_result_len` and released
//!   with `dit_result_free`.
//! - Bad input returns an error code, never a panic. A panic traps, which the
//!   host sees as a trap, so a trap is always a bug.
//!
//! The module carries no C code: the host gunzips a set file before `dit_parse`
//! and gzips a document after `dit_materialise`.
//!
//! [`ABI_VERSION`] changes whenever an export's name, signature or meaning
//! does, and the loader refuses a module whose version it does not expect.

mod pack;
#[cfg(test)]
mod tests;

use std::alloc::Layout;
use std::cell::Cell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use dit_core::{
    Daw, DawError, LeafEntry, LeafKind, MaterialiseError, ObjectId, ObjectKind, PartEntry,
    PartKind, Registry, SampleRef, SetMeta, StoreError, TreeObject, arrangement, decode_chunked,
    decode_pack_header_raw, decode_tree_text_leaf_ids, deep_diff, encode_chunked,
    encode_pack_header, encode_pack_record, encode_tree, materialise_xml, replaced_samples,
};
use pack::Pack;

pub const ABI_VERSION: u32 = 5;

/// The length of an object id.
const ID_LEN: usize = 32;

/// Why an export failed, as the number `dit_last_error` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ErrorCode {
    None = 0,
    /// The document is not one the DAW module understands.
    Malformed = 1,
    /// The stored data does not hold together: a missing, altered or truncated object.
    Corrupt = 2,
    /// The DAW module does not do this.
    Unsupported = 3,
    /// A null pointer with a length, an unknown DAW index or an unknown handle.
    BadArgument = 4,
}

impl From<DawError> for ErrorCode {
    fn from(error: DawError) -> Self {
        match error {
            DawError::Malformed(_) => Self::Malformed,
            DawError::Corrupt(_) => Self::Corrupt,
            DawError::Unsupported => Self::Unsupported,
        }
    }
}

impl From<StoreError> for ErrorCode {
    fn from(_: StoreError) -> Self {
        Self::Corrupt
    }
}

impl From<MaterialiseError> for ErrorCode {
    fn from(error: MaterialiseError) -> Self {
        match error {
            MaterialiseError::Store(error) => error.into(),
            MaterialiseError::Daw(error) => error.into(),
        }
    }
}

thread_local! {
    static LAST_ERROR: Cell<ErrorCode> = const { Cell::new(ErrorCode::None) };
}

/// Records how an export ended and passes its value on.
fn record<T>(result: Result<T, ErrorCode>) -> Option<T> {
    let (value, code) = match result {
        Ok(value) => (Some(value), ErrorCode::None),
        Err(code) => (None, code),
    };
    LAST_ERROR.set(code);
    value
}

static DAWS: LazyLock<Registry> = LazyLock::new(dit_daws::registry);

fn daw(index: u32) -> Result<&'static dyn Daw, ErrorCode> {
    let index = usize::try_from(index).map_err(|_| ErrorCode::BadArgument)?;
    DAWS.all().get(index).copied().ok_or(ErrorCode::BadArgument)
}

/// Results the host has not freed yet, by handle. A handle is never 0.
struct Handles {
    next: u32,
    results: HashMap<u32, Vec<u8>>,
}

impl Handles {
    fn insert(&mut self, bytes: Vec<u8>) -> u32 {
        loop {
            let handle = self.next;
            self.next = handle.checked_add(1).unwrap_or(1);
            if let Entry::Vacant(slot) = self.results.entry(handle) {
                slot.insert(bytes);
                return handle;
            }
        }
    }
}

static HANDLES: LazyLock<Mutex<Handles>> = LazyLock::new(|| {
    Mutex::new(Handles {
        next: 1,
        results: HashMap::new(),
    })
});

static PACK_BUILDERS: LazyLock<Mutex<Handles>> = LazyLock::new(|| {
    Mutex::new(Handles {
        next: 1,
        results: HashMap::new(),
    })
});

fn handles() -> MutexGuard<'static, Handles> {
    HANDLES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn pack_builders() -> MutexGuard<'static, Handles> {
    PACK_BUILDERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stores a result and returns its handle, or records the failure and returns 0.
fn publish(result: Result<Vec<u8>, ErrorCode>) -> u32 {
    record(result).map_or(0, |bytes| handles().insert(bytes))
}

/// # Safety
///
/// A non-null `ptr` is valid for reads of `len` bytes for the length of the
/// call. A null `ptr` with `len` 0 is empty input, since a host has no
/// allocation to pass for nothing (`dit_alloc(0)` is refused).
unsafe fn input<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], ErrorCode> {
    if ptr.is_null() {
        return if len == 0 {
            Ok(&[])
        } else {
            Err(ErrorCode::BadArgument)
        };
    }
    // SAFETY: `ptr` is non-null and the caller guarantees `len` readable bytes.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// # Safety
///
/// A non-null `ptr` is valid for reads of 32 bytes for the length of the call.
unsafe fn object_id(ptr: *const u8) -> Result<ObjectId, ErrorCode> {
    // SAFETY: the caller guarantees 32 readable bytes at a non-null `ptr`.
    let bytes = unsafe { input(ptr, ID_LEN) }?;
    let bytes = <[u8; ID_LEN]>::try_from(bytes).map_err(|_| ErrorCode::BadArgument)?;
    Ok(ObjectId::from_bytes(bytes))
}

#[unsafe(no_mangle)]
pub extern "C" fn dit_abi_version() -> u32 {
    ABI_VERSION
}

/// The code the most recent export recorded: 0 none, 1 malformed, 2 corrupt,
/// 3 unsupported, 4 bad argument.
#[unsafe(no_mangle)]
pub extern "C" fn dit_last_error() -> u32 {
    LAST_ERROR.get() as u32
}

/// Allocates `bytes` for the host to fill. Returns null and records
/// `BadArgument` for 0 bytes or a size memory cannot grow to.
#[unsafe(no_mangle)]
pub extern "C" fn dit_alloc(bytes: usize) -> *mut u8 {
    if bytes == 0 {
        record::<()>(Err(ErrorCode::BadArgument));
        return std::ptr::null_mut();
    }
    let Ok(layout) = Layout::from_size_align(bytes, 1) else {
        record::<()>(Err(ErrorCode::BadArgument));
        return std::ptr::null_mut();
    };
    // SAFETY: `bytes` is non-zero, so `layout` has non-zero size.
    let ptr = unsafe { std::alloc::alloc(layout) };
    if ptr.is_null() {
        record::<()>(Err(ErrorCode::BadArgument));
        return std::ptr::null_mut();
    }
    record(Ok(()));
    ptr
}

/// Resolves a DAW id (UTF-8, e.g. `"ableton"`) to its registry index, or returns `-1` and records
/// `BadArgument` when unknown or invalid UTF-8.
///
/// # Safety
///
/// A non-null `name` is valid for reads of `len` bytes for the length of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_daw_index(name: *const u8, len: usize) -> i32 {
    let lookup = || -> Result<i32, ErrorCode> {
        // SAFETY: caller guarantees `len` readable bytes at non-null `name`.
        let raw = unsafe { input(name, len) }?;
        let id = std::str::from_utf8(raw).map_err(|_| ErrorCode::BadArgument)?;
        let pos = DAWS
            .all()
            .iter()
            .position(|daw| daw.id() == id)
            .ok_or(ErrorCode::BadArgument)?;
        i32::try_from(pos).map_err(|_| ErrorCode::BadArgument)
    };
    record(lookup()).unwrap_or(-1)
}

/// Frees an allocation `dit_alloc(bytes)` returned. A null pointer or 0 bytes
/// is ignored. Preserves `LAST_ERROR` so callers freeing input buffers before
/// reading `dit_last_error()` do not lose the preceding failure code.
///
/// # Safety
///
/// A non-null `ptr` came from `dit_alloc` called with the same `bytes`, and has
/// not been freed since.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_free(ptr: *mut u8, bytes: usize) {
    if ptr.is_null() || bytes == 0 {
        return;
    }
    let Ok(layout) = Layout::from_size_align(bytes, 1) else {
        return;
    };
    // SAFETY: the caller guarantees `dit_alloc(bytes)` returned `ptr`, which
    // allocated with this same layout.
    unsafe { std::alloc::dealloc(ptr, layout) };
}

/// Parses the decoded XML document of a set into its `SetMeta`, as JSON. The
/// result is a handle, or 0 with the reason in `dit_last_error`.
///
/// # Safety
///
/// A non-null `xml` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_parse(daw_index: u32, xml: *const u8, len: usize) -> u32 {
    let parse = || {
        let daw = daw(daw_index)?;
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `xml`.
        let xml = unsafe { input(xml, len) }?;
        let meta = daw.parse(xml)?;
        serde_json::to_vec(&meta).map_err(|_| ErrorCode::Malformed)
    };
    publish(parse())
}

/// Rebuilds the XML document of a save from a pack of its objects: the tree at
/// `tree` and the side list Blob at `side`. The result is a handle, or 0 with
/// the reason in `dit_last_error`.
///
/// # Safety
///
/// A non-null `pack` is valid for reads of `len` bytes, and non-null `tree` and
/// `side` for 32 bytes each.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_materialise(
    daw_index: u32,
    pack: *const u8,
    len: usize,
    tree: *const u8,
    side: *const u8,
) -> u32 {
    let materialise = || {
        let daw = daw(daw_index)?;
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `pack`.
        let pack = unsafe { input(pack, len) }?;
        // SAFETY: the caller guarantees 32 readable bytes at each non-null id.
        let (tree, side) = unsafe { (object_id(tree)?, object_id(side)?) };
        let pack = Pack::parse(pack)?;
        Ok(materialise_xml(&pack, daw, &tree, &side)?)
    };
    publish(materialise())
}

/// Computes a structured `DeepDiff` JSON between `from_tree` and `to_tree` from
/// a Text-leaf-only pack of their objects (Tree objects and Text leaves only;
/// Blob leaves are never read and need not be in the pack). Optional JSON
/// buffers (`from_meta`, `to_meta`, `samples_replaced`) may be passed as null
/// with length 0 when absent. The result is a handle, or 0 with the reason in
/// `dit_last_error`.
///
/// # Safety
///
/// Each non-null slice pointer is valid for reads of its accompanying byte
/// length, and non-null `from_tree` and `to_tree` for 32 bytes each.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn dit_deep_diff(
    daw_index: u32,
    pack: *const u8,
    pack_len: usize,
    from_tree: *const u8,
    to_tree: *const u8,
    from_meta: *const u8,
    from_meta_len: usize,
    to_meta: *const u8,
    to_meta_len: usize,
    samples_replaced: *const u8,
    samples_replaced_len: usize,
) -> u32 {
    let run = || {
        let daw = daw(daw_index)?;
        // SAFETY: the caller guarantees each non-null pointer addresses its declared length.
        let (pack, from_tree, to_tree, from_meta, to_meta, samples_replaced) = unsafe {
            (
                input(pack, pack_len)?,
                object_id(from_tree)?,
                object_id(to_tree)?,
                input(from_meta, from_meta_len)?,
                input(to_meta, to_meta_len)?,
                input(samples_replaced, samples_replaced_len)?,
            )
        };
        let from_meta: Option<SetMeta> = if from_meta.is_empty() {
            None
        } else {
            serde_json::from_slice(from_meta).map_err(|_| ErrorCode::Malformed)?
        };
        let to_meta: Option<SetMeta> = if to_meta.is_empty() {
            None
        } else {
            serde_json::from_slice(to_meta).map_err(|_| ErrorCode::Malformed)?
        };
        let samples_replaced: Vec<String> = if samples_replaced.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice::<Option<Vec<String>>>(samples_replaced)
                .map_err(|_| ErrorCode::Malformed)?
                .unwrap_or_default()
        };
        let pack = Pack::parse(pack)?;
        let diff = deep_diff(
            &pack,
            daw,
            from_tree,
            from_meta.as_ref(),
            to_tree,
            to_meta.as_ref(),
            samples_replaced,
        )?;
        serde_json::to_vec(&diff).map_err(|_| ErrorCode::Malformed)
    };
    publish(run())
}

/// Reads the `Arrangement` JSON of the save whose tree is at `tree`, from the
/// same Text-leaf-only pack `dit_deep_diff` takes. `meta` is that save's
/// `SetMeta` JSON, which supplies the track names the stored leaves mask; pass
/// null with length 0 when absent. The result is a handle, or 0 with the reason
/// in `dit_last_error`.
///
/// # Safety
///
/// Each non-null slice pointer is valid for reads of its accompanying byte
/// length, and non-null `tree` for 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_arrangement(
    daw_index: u32,
    pack: *const u8,
    pack_len: usize,
    tree: *const u8,
    meta: *const u8,
    meta_len: usize,
) -> u32 {
    let run = || {
        let daw = daw(daw_index)?;
        // SAFETY: the caller guarantees each non-null pointer addresses its declared length.
        let (pack, tree, meta) = unsafe {
            (
                input(pack, pack_len)?,
                object_id(tree)?,
                input(meta, meta_len)?,
            )
        };
        let meta: Option<SetMeta> = if meta.is_empty() {
            None
        } else {
            serde_json::from_slice(meta).map_err(|_| ErrorCode::Malformed)?
        };
        let pack = Pack::parse(pack)?;
        let arrangement = arrangement(&pack, daw, tree, meta.as_ref())?;
        serde_json::to_vec(&arrangement).map_err(|_| ErrorCode::Malformed)
    };
    publish(run())
}

/// The address of a result's bytes, valid until `dit_result_free`. Null and a
/// recorded `BadArgument` for an unknown handle.
#[unsafe(no_mangle)]
pub extern "C" fn dit_result_ptr(handle: u32) -> *const u8 {
    let ptr = with_result(handle, |bytes| bytes.as_ptr());
    ptr.unwrap_or(std::ptr::null())
}

/// The length of a result's bytes. 0 and a recorded `BadArgument` for an
/// unknown handle.
#[unsafe(no_mangle)]
pub extern "C" fn dit_result_len(handle: u32) -> usize {
    with_result(handle, |bytes| bytes.len()).unwrap_or(0)
}

fn with_result<T>(handle: u32, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
    let value = handles().results.get(&handle).map(|bytes| read(bytes));
    record(value.ok_or(ErrorCode::BadArgument))
}

/// Frees a result. Returns 1 when it freed one, 0 for an unknown handle, which
/// also records `BadArgument`.
#[unsafe(no_mangle)]
pub extern "C" fn dit_result_free(handle: u32) -> u32 {
    let freed = handles().results.remove(&handle);
    u32::from(record(freed.map(drop).ok_or(ErrorCode::BadArgument)).is_some())
}

/// Computes the 32-byte object id (`SHA-256(kind byte ‖ body)`). The result
/// is a handle to 32 raw bytes, or 0 with the reason in `dit_last_error`.
///
/// # Safety
///
/// A non-null `body` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_object_id(kind: u8, body: *const u8, len: usize) -> u32 {
    let compute = || {
        let kind = ObjectKind::from_byte(kind).ok_or(ErrorCode::BadArgument)?;
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `body`.
        let body = unsafe { input(body, len) }?;
        Ok(ObjectId::of(kind, body).as_bytes().to_vec())
    };
    publish(compute())
}

/// Allocates an empty in-memory pack builder and returns its non-zero handle.
#[unsafe(no_mangle)]
pub extern "C" fn dit_pack_new() -> u32 {
    record(Ok(()));
    pack_builders().insert(Vec::new())
}

/// Appends one record (`[id 32][kind u8][payload_len u32 LE][payload]`) to
/// `builder`. When `id` is null, the id is computed as `ObjectId::of(kind, payload)`.
/// Returns 1 on success, or 0 with the reason in `dit_last_error`.
///
/// # Safety
///
/// A non-null `id` is valid for reads of 32 bytes, and a non-null `payload`
/// is valid for reads of `payload_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_pack_push(
    builder: u32,
    id: *const u8,
    kind: u8,
    payload: *const u8,
    payload_len: usize,
) -> u32 {
    let push = || -> Result<(), ErrorCode> {
        let kind = ObjectKind::from_byte(kind).ok_or(ErrorCode::BadArgument)?;
        // SAFETY: the caller guarantees `payload_len` readable bytes at a non-null `payload`.
        let payload = unsafe { input(payload, payload_len) }?;
        let id = if id.is_null() {
            ObjectId::of(kind, payload)
        } else {
            // SAFETY: the caller guarantees 32 readable bytes at a non-null `id`.
            unsafe { object_id(id) }?
        };
        let mut builders = pack_builders();
        let buf = builders
            .results
            .get_mut(&builder)
            .ok_or(ErrorCode::BadArgument)?;
        encode_pack_record(&id, kind, payload, buf).map_err(|_| ErrorCode::BadArgument)?;
        Ok(())
    };
    u32::from(record(push()).is_some())
}

/// Finishes a pack builder and publishes its encoded pack bytes as a result
/// handle (readable via `dit_result_ptr` / `dit_result_len` / `dit_result_free`).
/// Returns 0 with `BadArgument` for an unknown builder handle.
#[unsafe(no_mangle)]
pub extern "C" fn dit_pack_finish(builder: u32) -> u32 {
    let bytes = pack_builders()
        .results
        .remove(&builder)
        .ok_or(ErrorCode::BadArgument);
    publish(bytes)
}

/// Discards an unfinished pack builder. Returns 1 when freed, 0 with
/// `BadArgument` for an unknown handle.
#[unsafe(no_mangle)]
pub extern "C" fn dit_pack_free(builder: u32) -> u32 {
    let freed = pack_builders().results.remove(&builder);
    u32::from(record(freed.map(drop).ok_or(ErrorCode::BadArgument)).is_some())
}

/// Encodes one 37-byte pack record header (`[id 32][kind u8][payload_len u32 LE]`).
/// Returns a result handle, or 0 with `BadArgument` if `id` is null or `kind` is unknown.
///
/// # Safety
///
/// A non-null `id` is valid for reads of 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_pack_record_header(id: *const u8, kind: u8, payload_len: u32) -> u32 {
    let encode = || {
        let kind = ObjectKind::from_byte(kind).ok_or(ErrorCode::BadArgument)?;
        // SAFETY: the caller guarantees 32 readable bytes at a non-null `id`.
        let id = unsafe { object_id(id) }?;
        Ok(encode_pack_header(&id, kind, payload_len).to_vec())
    };
    publish(encode())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DecodedPackHeaderJson {
    hash: ObjectId,
    kind: u8,
    valid_kind: bool,
    length: u32,
}

/// Decodes a 37-byte pack record header into JSON `{ hash, kind, validKind, length }`.
/// Preserves unknown kind bytes with `validKind: false` so streaming callers can
/// enforce size limits and kind checks in protocol order. Returns 0 with `Corrupt`
/// if `len != 37`.
///
/// # Safety
///
/// A non-null `header` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_decode_pack_header(header: *const u8, len: usize) -> u32 {
    let decode = || {
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `header`.
        let bytes = unsafe { input(header, len) }?;
        let raw = decode_pack_header_raw(bytes)?;
        serde_json::to_vec(&DecodedPackHeaderJson {
            hash: raw.id,
            kind: raw.kind_byte,
            valid_kind: raw.kind.is_some(),
            length: raw.payload_len,
        })
        .map_err(|_| ErrorCode::Malformed)
    };
    publish(decode())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum PartKindJson {
    Gap,
    Track,
    Section,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum LeafKindJson {
    Text,
    Blob,
}

#[derive(serde::Deserialize)]
struct LeafSpecJson {
    kind: LeafKindJson,
    #[serde(default)]
    tag: Option<String>,
    object: ObjectId,
}

#[derive(serde::Deserialize)]
struct PartSpecJson {
    kind: PartKindJson,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    id: Option<String>,
    leaves: Vec<LeafSpecJson>,
}

#[derive(serde::Deserialize)]
struct TreeSpecJson {
    parts: Vec<PartSpecJson>,
}

/// Encodes a JSON tree specification into the binary `Tree` object body format.
/// Returns a handle to the encoded bytes, or 0 with `Malformed` on invalid JSON.
///
/// # Safety
///
/// A non-null `spec` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_encode_tree(spec: *const u8, len: usize) -> u32 {
    let encode = || {
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `spec`.
        let bytes = unsafe { input(spec, len) }?;
        let spec: TreeSpecJson = serde_json::from_slice(bytes).map_err(|_| ErrorCode::Malformed)?;
        let tree = TreeObject {
            parts: spec
                .parts
                .into_iter()
                .map(|part| PartEntry {
                    kind: match part.kind {
                        PartKindJson::Gap => PartKind::Gap,
                        PartKindJson::Track => PartKind::Track,
                        PartKindJson::Section => PartKind::Section,
                    },
                    tag: part.tag,
                    id: part.id,
                    leaves: part
                        .leaves
                        .into_iter()
                        .map(|leaf| LeafEntry {
                            kind: match leaf.kind {
                                LeafKindJson::Text => LeafKind::Text,
                                LeafKindJson::Blob => LeafKind::Blob,
                            },
                            tag: leaf.tag,
                            object: leaf.object,
                        })
                        .collect(),
                })
                .collect(),
        };
        Ok(encode_tree(&tree))
    };
    publish(encode())
}

/// Decodes a binary `Tree` object body and returns the hex object ids of its
/// `LeafKind::Text` leaves in tree order (skipping `LeafKind::Blob` leaves) as
/// a JSON array of strings. Returns 0 with `Corrupt` for a malformed tree.
///
/// # Safety
///
/// A non-null `tree` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_decode_tree_text_leaves(tree: *const u8, len: usize) -> u32 {
    let decode = || {
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `tree`.
        let bytes = unsafe { input(tree, len) }?;
        let ids = decode_tree_text_leaf_ids(bytes)?;
        serde_json::to_vec(&ids).map_err(|_| ErrorCode::Malformed)
    };
    publish(decode())
}

/// Encodes a JSON array of hex object ids into a binary `Chunked` object body.
/// Returns 0 with `Malformed` on invalid JSON or hex ids.
///
/// # Safety
///
/// A non-null `ids` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_encode_chunked(ids: *const u8, len: usize) -> u32 {
    let encode = || {
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `ids`.
        let bytes = unsafe { input(ids, len) }?;
        let ids: Vec<ObjectId> = serde_json::from_slice(bytes).map_err(|_| ErrorCode::Malformed)?;
        Ok(encode_chunked(&ids))
    };
    publish(encode())
}

/// Decodes a binary `Chunked` object body into a JSON array of hex object ids.
/// Returns 0 with `Corrupt` if the body length is not a multiple of 32 bytes.
///
/// # Safety
///
/// A non-null `body` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_decode_chunked(body: *const u8, len: usize) -> u32 {
    let decode = || {
        // SAFETY: the caller guarantees `len` readable bytes at a non-null `body`.
        let bytes = unsafe { input(body, len) }?;
        let ids = decode_chunked(bytes)?;
        serde_json::to_vec(&ids).map_err(|_| ErrorCode::Malformed)
    };
    publish(decode())
}

/// Computes the file names of tracked project samples whose object id changed
/// between `earlier` and `later` (each a JSON array of `SampleRef`, or empty
/// buffer when absent). Returns a JSON array of strings, or 0 with `Malformed`.
///
/// # Safety
///
/// Each non-null slice pointer is valid for reads of its accompanying byte length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dit_replaced_samples(
    earlier: *const u8,
    earlier_len: usize,
    later: *const u8,
    later_len: usize,
) -> u32 {
    let run = || {
        // SAFETY: the caller guarantees each non-null pointer addresses its declared length.
        let (earlier, later) = unsafe { (input(earlier, earlier_len)?, input(later, later_len)?) };
        let earlier: Vec<SampleRef> = if earlier.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice(earlier).map_err(|_| ErrorCode::Malformed)?
        };
        let later: Vec<SampleRef> = if later.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice(later).map_err(|_| ErrorCode::Malformed)?
        };
        let names = replaced_samples(&earlier, &later);
        serde_json::to_vec(&names).map_err(|_| ErrorCode::Malformed)
    };
    publish(run())
}
