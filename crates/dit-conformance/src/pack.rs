//! Pack encoding, decoding, and synthetic object builders for black-box hub
//! conformance testing.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;

use dit_core::meta::{ClipCounts, PluginInfo, SetMeta, SetStructure, StructureTrack, TrackKind};
use dit_core::repo::{Commit, CommitKind, Save};
use dit_core::store::cdc;
use dit_core::store::{
    LEAF_INLINE_MAX, LeafEntry, ObjectId, ObjectKind, PartEntry, TreeObject, decode_chunked,
    decode_tree, encode_chunked, encode_tree,
};
use dit_core::tree::{LeafKind, PartKind};
use sha2::{Digest, Sha256};

/// Maximum compressed or decompressed object size allowed by the protocol.
pub const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// Fixed pack record header size: 32-byte ID + 1-byte kind + 4-byte LE length.
pub const RECORD_HEADER_BYTES: usize = 32 + 1 + 4;

const ZSTD_LEVEL: i32 = 3;

/// One self-contained object ready for pack upload or verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltObject {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub body: Vec<u8>,
    pub frame: Vec<u8>,
}

impl BuiltObject {
    /// Builds an object and its zstd-compressed `kind || body` frame.
    pub fn new(kind: ObjectKind, body: Vec<u8>) -> Result<Self, String> {
        let id = ObjectId::of(kind, &body);
        let mut raw = Vec::with_capacity(body.len() + 1);
        raw.push(kind.as_byte());
        raw.extend_from_slice(&body);
        let frame = zstd::bulk::compress(&raw, ZSTD_LEVEL)
            .map_err(|err| format!("compress object {id}: {err}"))?;
        Ok(Self {
            id,
            kind,
            body,
            frame,
        })
    }

    /// Encodes a single pack record (`[id 32][kind u8][len u32 LE][frame]`).
    pub fn encode_record(&self) -> Vec<u8> {
        encode_raw_record(&self.id, self.kind.as_byte(), &self.frame)
    }
}

/// Encodes one raw pack record header and frame without validating its contents
/// (used both for valid packs and for negative validation tests).
pub fn encode_raw_record(id: &ObjectId, kind_byte: u8, frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RECORD_HEADER_BYTES + frame.len());
    out.extend_from_slice(id.as_bytes());
    out.push(kind_byte);
    out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    out.extend_from_slice(frame);
    out
}

/// Encodes a slice of objects into a single binary pack.
pub fn encode_pack(objects: &[BuiltObject]) -> Vec<u8> {
    let total: usize = objects
        .iter()
        .map(|obj| RECORD_HEADER_BYTES + obj.frame.len())
        .sum();
    let mut out = Vec::with_capacity(total);
    for obj in objects {
        out.extend_from_slice(obj.id.as_bytes());
        out.push(obj.kind.as_byte());
        out.extend_from_slice(&(obj.frame.len() as u32).to_le_bytes());
        out.extend_from_slice(&obj.frame);
    }
    out
}

/// One verified object decoded from a `POST .../objects/fetch` pack response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedObject {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub body: Vec<u8>,
}

/// Parses and strictly verifies a fetched binary pack against the ordered list
/// of expected unique hashes.
pub fn decode_and_verify_pack(
    bytes: &[u8],
    expected_order: &[ObjectId],
) -> Result<Vec<DecodedObject>, String> {
    let mut decoded = Vec::with_capacity(expected_order.len());
    let mut rest = bytes;
    let mut index = 0usize;

    while !rest.is_empty() {
        let header = rest
            .get(..RECORD_HEADER_BYTES)
            .ok_or_else(|| "fetch pack truncated inside record header".to_string())?;
        let id = ObjectId::from_bytes(header[..32].try_into().expect("32-byte id"));
        let kind_byte = header[32];
        let length = u32::from_le_bytes(header[33..37].try_into().expect("4-byte len")) as usize;

        if length > MAX_OBJECT_BYTES {
            return Err(format!(
                "object {id} frame exceeds {MAX_OBJECT_BYTES} bytes"
            ));
        }
        let end = RECORD_HEADER_BYTES
            .checked_add(length)
            .ok_or_else(|| format!("object {id} record length overflow"))?;
        let frame = rest
            .get(RECORD_HEADER_BYTES..end)
            .ok_or_else(|| format!("fetch pack truncated inside frame for {id}"))?;
        rest = &rest[end..];

        let expected = expected_order
            .get(index)
            .ok_or_else(|| format!("fetch pack returned unsolicited extra object {id}"))?;
        if id != *expected {
            return Err(format!(
                "fetch pack record {index} had id {id}, expected {expected}"
            ));
        }

        let kind = ObjectKind::from_byte(kind_byte)
            .ok_or_else(|| format!("object {id} has unknown kind byte {kind_byte}"))?;
        let decoder = zstd::stream::read::Decoder::new(frame)
            .map_err(|err| format!("object {id} failed to initialize zstd decoder: {err}"))?;
        let mut raw = Vec::new();
        decoder
            .take(MAX_OBJECT_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .map_err(|err| format!("object {id} failed to decompress: {err}"))?;
        if raw.len() > MAX_OBJECT_BYTES {
            return Err(format!(
                "object {id} decompressed payload exceeds {MAX_OBJECT_BYTES} bytes"
            ));
        }
        if raw.first() != Some(&kind_byte) {
            return Err(format!(
                "object {id} frame kind byte {:?} does not match header kind {kind_byte}",
                raw.first()
            ));
        }
        let body = raw.split_off(1);
        let computed = ObjectId::of(kind, &body);
        if computed != id {
            return Err(format!(
                "object {id} SHA-256 mismatch (computed {computed})"
            ));
        }
        decoded.push(DecodedObject { id, kind, body });
        index += 1;
    }

    if index != expected_order.len() {
        return Err(format!(
            "fetch pack returned {index} records, expected {}",
            expected_order.len()
        ));
    }

    Ok(decoded)
}

/// Cuts `bytes` using dit's CDC parameters when larger than `LEAF_INLINE_MAX`,
/// returning `(root_leaf_id, objects_in_order)` where `objects_in_order` holds
/// the root leaf (`Blob` or `Chunked`) plus every chunk `Blob`.
pub fn build_leaf_objects(bytes: &[u8]) -> Result<(ObjectId, Vec<BuiltObject>), String> {
    if bytes.len() <= LEAF_INLINE_MAX {
        let blob = BuiltObject::new(ObjectKind::Blob, bytes.to_vec())?;
        let id = blob.id;
        return Ok((id, vec![blob]));
    }
    let ranges = cdc::chunk_ranges(bytes);
    let mut chunk_ids = Vec::with_capacity(ranges.len());
    let mut objects = Vec::with_capacity(ranges.len() + 1);
    for range in ranges {
        let chunk = BuiltObject::new(ObjectKind::Blob, bytes[range].to_vec())?;
        chunk_ids.push(chunk.id);
        objects.push(chunk);
    }
    let chunked = BuiltObject::new(ObjectKind::Chunked, encode_chunked(&chunk_ids))?;
    let id = chunked.id;
    objects.insert(0, chunked);
    Ok((id, objects))
}

/// Deterministic pseudo-random bytes for synthetic large leaves (> 256 KiB).
pub fn deterministic_bytes(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

/// All objects that make up a synthetic document save + commit.
#[derive(Debug, Clone)]
pub struct BuiltCommitBundle {
    pub save: Save,
    pub save_obj: BuiltObject,
    pub commit: Commit,
    pub commit_obj: BuiltObject,
    /// Content objects needed to rebuild the save (`Tree`, `side`, leaves, chunks).
    pub content_objects: Vec<BuiltObject>,
    /// Expected bytes of the large chunked leaf, when present.
    pub chunked_leaf_id: Option<ObjectId>,
    pub chunked_leaf_bytes: Option<Vec<u8>>,
    /// Expected bytes of the raw file, when this is a raw unreadable save.
    pub raw_bytes: Option<Vec<u8>>,
}

impl BuiltCommitBundle {
    /// Deduplicated content object IDs for `POST /repos/:id/commits` `saves[].objects`.
    pub fn content_ids(&self) -> Vec<ObjectId> {
        dedup_ids(self.content_objects.iter().map(|obj| obj.id))
    }

    /// All objects including the `Save` (kind 4) and `Commit` (kind 5) lineage objects.
    pub fn all_objects(&self) -> Vec<BuiltObject> {
        let mut seen = HashMap::new();
        let mut out = Vec::new();
        for obj in self
            .content_objects
            .iter()
            .chain([&self.save_obj, &self.commit_obj])
        {
            if seen.insert(obj.id, ()).is_none() {
                out.push(obj.clone());
            }
        }
        out
    }
}

/// Parameters for building a synthetic document save and commit.
pub struct DocumentCommitSpec<'a> {
    pub set_id: &'a str,
    pub branch: &'a str,
    pub parent: Option<ObjectId>,
    pub merge_parent: Option<ObjectId>,
    pub tempo: &'a str,
    pub message: &'a str,
    pub machine: &'a str,
    pub file_updated_at: i64,
    pub committed_at: i64,
    pub chunk_seed: u32,
}

/// Builds a valid document `Save`, `Tree`, `side`, leaves (including one
/// `Chunked` blob leaf > 256 KiB), and `Commit`.
pub fn build_document_commit(spec: &DocumentCommitSpec<'_>) -> Result<BuiltCommitBundle, String> {
    let header_text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Ableton><LiveSet><Tempo Value=\"{}\"/>",
        spec.tempo
    );
    let track_text = format!(
        "<MidiTrack Id=\"1\"><Name Value=\"Lead\"/><Tempo Value=\"{}\"/></MidiTrack>",
        spec.tempo
    );
    let footer_text = "</LiveSet></Ableton>";
    // 320 KiB guarantees CDC chunking (> 256 KiB LEAF_INLINE_MAX).
    let chunked_bytes = deterministic_bytes(320 * 1024, spec.chunk_seed);

    let (gap_id, gap_objs) = build_leaf_objects(header_text.as_bytes())?;
    let (track_text_id, track_text_objs) = build_leaf_objects(track_text.as_bytes())?;
    let (chunked_id, chunked_objs) = build_leaf_objects(&chunked_bytes)?;
    let (footer_id, footer_objs) = build_leaf_objects(footer_text.as_bytes())?;

    let tree_obj_struct = TreeObject {
        parts: vec![
            PartEntry {
                kind: PartKind::Gap,
                tag: None,
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: gap_id,
                }],
            },
            PartEntry {
                kind: PartKind::Track,
                tag: Some("MidiTrack".to_string()),
                id: Some("1".to_string()),
                leaves: vec![
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: Some("head".to_string()),
                        object: track_text_id,
                    },
                    LeafEntry {
                        kind: LeafKind::Blob,
                        tag: Some("ProcessorState".to_string()),
                        object: chunked_id,
                    },
                ],
            },
            PartEntry {
                kind: PartKind::Gap,
                tag: None,
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: footer_id,
                }],
            },
        ],
    };

    let tree_bytes = encode_tree(&tree_obj_struct);
    // Sanity-check our own encoding round-trips through `decode_tree`.
    let round_tripped = decode_tree(&tree_bytes).map_err(|e| format!("decode_tree: {e}"))?;
    if round_tripped != tree_obj_struct {
        return Err("internal error: TreeObject failed round-trip".to_string());
    }
    let tree_obj = BuiltObject::new(ObjectKind::Tree, tree_bytes)?;

    let side_values = vec!["101".to_string(), "202".to_string()];
    let side_json =
        serde_json::to_vec(&side_values).map_err(|e| format!("serialize side list: {e}"))?;
    let side_obj = BuiltObject::new(ObjectKind::Blob, side_json)?;

    let mut xml_hasher = Sha256::new();
    xml_hasher.update(header_text.as_bytes());
    xml_hasher.update(track_text.as_bytes());
    xml_hasher.update(&chunked_bytes);
    xml_hasher.update(footer_text.as_bytes());
    let xml_hash = hex::encode(xml_hasher.finalize());

    let mut plugins = BTreeMap::new();
    plugins.insert(
        "ConformanceSynth".to_string(),
        PluginInfo {
            host: "vst3".to_string(),
            manufacturer: Some("dit".to_string()),
        },
    );

    let meta = SetMeta {
        tempo: Some(spec.tempo.to_string()),
        time_signature: Some("4/4".to_string()),
        root_note: Some("C".to_string()),
        scale: Some("Minor".to_string()),
        tracks_count: Some(1),
        scenes_count: Some(1),
        daw_version: Some("12.3".to_string()),
        sample_paths: Some(Vec::new()),
        structure: Some(SetStructure {
            tracks: vec![StructureTrack {
                kind: TrackKind::Midi,
                name: "Lead".to_string(),
                devices: vec!["ConformanceSynth".to_string()],
                id: Some(1),
                group_id: None,
                color: Some("#44aaee".to_string()),
            }],
            clips: Some(ClipCounts { audio: 0, midi: 1 }),
            scenes: Some(1),
            plugins: Some(plugins),
            truncated: Some(false),
        }),
        blob_digests: None,
    };

    let save = Save {
        set_id: spec.set_id.to_string(),
        branch: spec.branch.to_string(),
        xml_hash: Some(xml_hash),
        tree: Some(tree_obj.id),
        side: Some(side_obj.id),
        raw: None,
        file_updated_at: spec.file_updated_at,
        machine: spec.machine.to_string(),
        meta: Some(meta),
        view_only: false,
        unreadable: false,
        samples: Vec::new(),
    };
    let save_bytes = serde_json::to_vec(&save).map_err(|e| format!("serialize save: {e}"))?;
    let save_obj = BuiltObject::new(ObjectKind::Save, save_bytes)?;

    let commit = Commit {
        set_id: spec.set_id.to_string(),
        branch: spec.branch.to_string(),
        save: save_obj.id,
        parent: spec.parent,
        merge_parent: spec.merge_parent,
        message: spec.message.to_string(),
        author: "dit-conformance".to_string(),
        kind: CommitKind::User,
        at: spec.committed_at,
    };
    let commit_bytes = serde_json::to_vec(&commit).map_err(|e| format!("serialize commit: {e}"))?;
    let commit_obj = BuiltObject::new(ObjectKind::Commit, commit_bytes)?;

    let mut content_objects = vec![tree_obj, side_obj];
    content_objects.extend(gap_objs);
    content_objects.extend(track_text_objs);
    content_objects.extend(chunked_objs);
    content_objects.extend(footer_objs);

    Ok(BuiltCommitBundle {
        save,
        save_obj,
        commit,
        commit_obj,
        content_objects,
        chunked_leaf_id: Some(chunked_id),
        chunked_leaf_bytes: Some(chunked_bytes),
        raw_bytes: None,
    })
}

/// Parameters for building a raw (unreadable) save and commit.
pub struct RawCommitSpec<'a> {
    pub set_id: &'a str,
    pub branch: &'a str,
    pub parent: Option<ObjectId>,
    pub raw_bytes: Vec<u8>,
    pub message: &'a str,
    pub machine: &'a str,
    pub file_updated_at: i64,
    pub committed_at: i64,
}

/// Builds a valid raw unreadable `Save` (`raw` leaf, no `xmlHash`/`tree`/`side`/`meta`)
/// and its `Commit`.
pub fn build_raw_commit(spec: RawCommitSpec<'_>) -> Result<BuiltCommitBundle, String> {
    let (raw_id, raw_objs) = build_leaf_objects(&spec.raw_bytes)?;
    let save = Save {
        set_id: spec.set_id.to_string(),
        branch: spec.branch.to_string(),
        xml_hash: None,
        tree: None,
        side: None,
        raw: Some(raw_id),
        file_updated_at: spec.file_updated_at,
        machine: spec.machine.to_string(),
        meta: None,
        view_only: false,
        unreadable: true,
        samples: Vec::new(),
    };
    let save_bytes = serde_json::to_vec(&save).map_err(|e| format!("serialize raw save: {e}"))?;
    let save_obj = BuiltObject::new(ObjectKind::Save, save_bytes)?;

    let commit = Commit {
        set_id: spec.set_id.to_string(),
        branch: spec.branch.to_string(),
        save: save_obj.id,
        parent: spec.parent,
        merge_parent: None,
        message: spec.message.to_string(),
        author: "dit-conformance".to_string(),
        kind: CommitKind::User,
        at: spec.committed_at,
    };
    let commit_bytes = serde_json::to_vec(&commit).map_err(|e| format!("serialize commit: {e}"))?;
    let commit_obj = BuiltObject::new(ObjectKind::Commit, commit_bytes)?;

    Ok(BuiltCommitBundle {
        save,
        save_obj,
        commit,
        commit_obj,
        content_objects: raw_objs,
        chunked_leaf_id: None,
        chunked_leaf_bytes: None,
        raw_bytes: Some(spec.raw_bytes),
    })
}

/// Reassembles a `Blob` or `Chunked` leaf from an in-memory object map.
pub fn reassemble_leaf(
    objects: &HashMap<ObjectId, (ObjectKind, Vec<u8>)>,
    leaf_id: &ObjectId,
) -> Result<Vec<u8>, String> {
    let (kind, body) = objects
        .get(leaf_id)
        .ok_or_else(|| format!("missing leaf object {leaf_id}"))?;
    match kind {
        ObjectKind::Blob => Ok(body.clone()),
        ObjectKind::Chunked => {
            let chunk_ids = decode_chunked(body)
                .map_err(|err| format!("decode chunked leaf {leaf_id}: {err}"))?;
            let mut out = Vec::new();
            for chunk_id in chunk_ids {
                let (chunk_kind, chunk_body) = objects
                    .get(&chunk_id)
                    .ok_or_else(|| format!("missing chunk {chunk_id} of leaf {leaf_id}"))?;
                if *chunk_kind != ObjectKind::Blob {
                    return Err(format!(
                        "chunk {chunk_id} of leaf {leaf_id} has kind {chunk_kind:?}, expected Blob"
                    ));
                }
                out.extend_from_slice(chunk_body);
            }
            Ok(out)
        }
        other => Err(format!("object {leaf_id} has kind {other:?}, not a leaf")),
    }
}

/// Deduplicates object IDs while preserving first-seen order.
pub fn dedup_ids(ids: impl IntoIterator<Item = ObjectId>) -> Vec<ObjectId> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_round_trips_and_verifies_order_and_hashes() {
        let a = BuiltObject::new(ObjectKind::Blob, b"hello".to_vec()).unwrap();
        let b = BuiltObject::new(ObjectKind::Save, br#"{"ok":true}"#.to_vec()).unwrap();
        let pack = encode_pack(&[a.clone(), b.clone()]);
        let decoded = decode_and_verify_pack(&pack, &[a.id, b.id]).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].body, b"hello");
        assert_eq!(decoded[1].kind, ObjectKind::Save);
    }

    #[test]
    fn pack_decoder_rejects_corrupt_hash_and_wrong_order() {
        let a = BuiltObject::new(ObjectKind::Blob, b"alpha".to_vec()).unwrap();
        let b = BuiltObject::new(ObjectKind::Blob, b"beta".to_vec()).unwrap();

        let pack = encode_pack(&[a.clone(), b.clone()]);
        assert!(decode_and_verify_pack(&pack, &[b.id, a.id]).is_err());

        let forged = encode_raw_record(&a.id, ObjectKind::Blob.as_byte(), &b.frame);
        assert!(decode_and_verify_pack(&forged, &[a.id]).is_err());

        assert!(decode_and_verify_pack(&pack[..pack.len() - 1], &[a.id, b.id]).is_err());
    }

    #[test]
    fn document_commit_includes_chunked_leaf_that_reassembles_identically() {
        let bundle = build_document_commit(&DocumentCommitSpec {
            set_id: "0123456789abcdef",
            branch: "main",
            parent: None,
            merge_parent: None,
            tempo: "124",
            message: "Initial",
            machine: "test-host",
            file_updated_at: 1_700_000_000_000,
            committed_at: 1_700_000_000_500,
            chunk_seed: 42,
        })
        .unwrap();

        let chunked_id = bundle.chunked_leaf_id.unwrap();
        let expected_bytes = bundle.chunked_leaf_bytes.as_ref().unwrap();
        let map: HashMap<ObjectId, (ObjectKind, Vec<u8>)> = bundle
            .all_objects()
            .into_iter()
            .map(|o| (o.id, (o.kind, o.body)))
            .collect();
        assert_eq!(map[&chunked_id].0, ObjectKind::Chunked);
        assert_eq!(reassemble_leaf(&map, &chunked_id).unwrap(), *expected_bytes);
    }
}
