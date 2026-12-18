//! Blob-aware part equality and diff-byte helpers shared across web WASM and desktop store diffs.

use std::collections::BTreeMap;
#[cfg(feature = "store")]
use std::collections::HashSet;

#[cfg(feature = "store")]
use crate::daw::Daw;
#[cfg(feature = "store")]
use crate::store::{ObjectId, read_tree_object};
use crate::store::{ObjectRead, PartEntry, StoreError, read_leaf};
use crate::tree::LeafKind;

/// Joins a part's masked `Text` leaves into one buffer, substituting each `Blob` leaf with its
/// precomputed normalized digest from `blob_digests` when available (else its raw `ObjectId`),
/// without ever reading any `Blob` leaf from `objects`.
pub(crate) fn part_diff_bytes_with_digests(
    objects: &impl ObjectRead,
    part: &PartEntry,
    blob_digests: Option<&BTreeMap<String, String>>,
) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::new();
    for leaf in &part.leaves {
        match leaf.kind {
            LeafKind::Text => {
                let bytes = read_leaf(objects, &leaf.object)?;
                out.extend_from_slice(&bytes);
            }
            LeafKind::Blob => {
                out.extend_from_slice(b"blob:");
                let raw = leaf.object.to_string();
                let marker = blob_digests
                    .and_then(|map| map.get(&raw))
                    .map(String::as_str)
                    .unwrap_or(&raw);
                out.extend_from_slice(marker.as_bytes());
            }
        }
    }
    Ok(out)
}

/// Returns `true` when two paired parts have identical shape and `Text` leaves, and every
/// differing `Blob` leaf resolves to the same normalized digest in `a_digests`/`b_digests`.
/// Works without reading any `Blob` leaves from storage (shared by both web WASM and desktop).
pub(super) fn parts_equal_via_digests(
    a: &PartEntry,
    a_digests: Option<&BTreeMap<String, String>>,
    b: &PartEntry,
    b_digests: Option<&BTreeMap<String, String>>,
) -> bool {
    if a.kind == b.kind && a.tag == b.tag && a.id == b.id && a.leaves == b.leaves {
        return true;
    }
    if a_digests.is_none() && b_digests.is_none() {
        return false;
    }
    if a.kind != b.kind || a.tag != b.tag || a.id != b.id || a.leaves.len() != b.leaves.len() {
        return false;
    }
    for (la, lb) in a.leaves.iter().zip(&b.leaves) {
        if la.kind != lb.kind || la.tag != lb.tag {
            return false;
        }
        if la.object == lb.object {
            continue;
        }
        match la.kind {
            LeafKind::Text => return false,
            LeafKind::Blob => {
                let a_raw = la.object.to_string();
                let b_raw = lb.object.to_string();
                let a_norm = a_digests
                    .and_then(|map| map.get(&a_raw))
                    .map(String::as_str)
                    .unwrap_or(&a_raw);
                let b_norm = b_digests
                    .and_then(|map| map.get(&b_raw))
                    .map(String::as_str)
                    .unwrap_or(&b_raw);
                if a_norm != b_norm {
                    return false;
                }
            }
        }
    }
    true
}

/// Returns whether two paired parts are identical after applying [`Daw::blob_diff_digest`] to
/// differing `LeafKind::Blob` leaves. Never reads any leaf when raw entries match, when leaf
/// shapes differ, or when any `LeafKind::Text` leaf differs.
#[cfg(feature = "store")]
pub(crate) fn parts_effectively_equal(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    a: &PartEntry,
    b: &PartEntry,
) -> Result<bool, StoreError> {
    if a.kind == b.kind && a.tag == b.tag && a.id == b.id && a.leaves == b.leaves {
        return Ok(true);
    }
    if a.kind != b.kind || a.tag != b.tag || a.id != b.id || a.leaves.len() != b.leaves.len() {
        return Ok(false);
    }
    let mut differing_blobs = Vec::new();
    for (la, lb) in a.leaves.iter().zip(&b.leaves) {
        if la.kind != lb.kind || la.tag != lb.tag {
            return Ok(false);
        }
        if la.object == lb.object {
            continue;
        }
        match la.kind {
            LeafKind::Text => return Ok(false),
            LeafKind::Blob => differing_blobs.push((la, lb)),
        }
    }
    for (la, lb) in differing_blobs {
        let a_bytes = read_leaf(objects, &la.object)?;
        let b_bytes = read_leaf(objects, &lb.object)?;
        if daw.blob_diff_digest(la.tag.as_deref(), &a_bytes)
            != daw.blob_diff_digest(lb.tag.as_deref(), &b_bytes)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns whether two stored trees are effectively equal once differing `LeafKind::Blob` leaves
/// are compared through [`Daw::blob_diff_digest`]. Gap text leaves (locators, scale) are compared
/// by exact object id.
#[cfg(feature = "store")]
pub(crate) fn trees_effectively_equal(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    a_tree_id: &ObjectId,
    b_tree_id: &ObjectId,
) -> Result<bool, StoreError> {
    if a_tree_id == b_tree_id {
        return Ok(true);
    }
    let a_tree = read_tree_object(objects, a_tree_id)?;
    let b_tree = read_tree_object(objects, b_tree_id)?;
    if a_tree.parts.len() != b_tree.parts.len() {
        return Ok(false);
    }
    for (pa, pb) in a_tree.parts.iter().zip(&b_tree.parts) {
        if !parts_effectively_equal(objects, daw, pa, pb)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Joins two paired parts into diffable XML buffers, keeping zero-read `blob:<object-id>` markers
/// for unchanged blobs and substituting `blob:<normalized-digest>` only for differing `Blob`
/// leaves so normalized-equal plugin blobs match across sides.
#[cfg(feature = "store")]
pub(crate) fn part_diff_bytes_paired(
    objects: &impl ObjectRead,
    daw: &dyn Daw,
    a_part: &PartEntry,
    b_part: &PartEntry,
) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
    let shared_blobs: HashSet<ObjectId> = {
        let a_blobs: HashSet<ObjectId> = a_part
            .leaves
            .iter()
            .filter(|l| l.kind == LeafKind::Blob)
            .map(|l| l.object)
            .collect();
        b_part
            .leaves
            .iter()
            .filter(|l| l.kind == LeafKind::Blob && a_blobs.contains(&l.object))
            .map(|l| l.object)
            .collect()
    };

    let render = |part: &PartEntry| -> Result<Vec<u8>, StoreError> {
        let mut out = Vec::new();
        for leaf in &part.leaves {
            match leaf.kind {
                LeafKind::Text => {
                    let bytes = read_leaf(objects, &leaf.object)?;
                    out.extend_from_slice(&bytes);
                }
                LeafKind::Blob => {
                    out.extend_from_slice(b"blob:");
                    if shared_blobs.contains(&leaf.object) {
                        out.extend_from_slice(leaf.object.to_string().as_bytes());
                    } else {
                        let bytes = read_leaf(objects, &leaf.object)?;
                        let digest = daw.blob_diff_digest(leaf.tag.as_deref(), &bytes);
                        out.extend_from_slice(hex::encode(digest).as_bytes());
                    }
                }
            }
        }
        Ok(out)
    };

    Ok((render(a_part)?, render(b_part)?))
}
