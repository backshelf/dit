use std::fs;
use std::path::Path;

use dit_core::{
    Arrangement, Daw, DeepChangeStatus, DeepDiff, LeafKind, ObjectId, ObjectKind, ObjectRead, Repo,
    Save, Store, read_tree_object,
};
use dit_daw_ableton::Ableton;

use super::*;

const FIXTURE_PROJECT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../dit-daw-ableton/fixtures/Contract Fixtures Project"
);
const SET: &str = "Arranged Set.als";

fn ableton() -> u32 {
    DAWS.all()
        .iter()
        .position(|daw| daw.id() == "ableton")
        .expect("the registry holds the ableton module") as u32
}

/// The fixture set's document, gunzipped the way the host does before `dit_parse`.
fn fixture_document() -> Vec<u8> {
    let file = fs::read(Path::new(FIXTURE_PROJECT).join(SET)).unwrap();
    Ableton.decode(&file).unwrap()
}

fn parse(daw: u32, xml: &[u8]) -> u32 {
    // SAFETY: `xml` is a live slice of `xml.len()` bytes.
    unsafe { dit_parse(daw, xml.as_ptr(), xml.len()) }
}

fn materialise(daw: u32, pack: &[u8], tree: &ObjectId, side: &ObjectId) -> u32 {
    // SAFETY: `pack` is a live slice of `pack.len()` bytes and each id is 32 live bytes.
    unsafe {
        dit_materialise(
            daw,
            pack.as_ptr(),
            pack.len(),
            tree.as_bytes().as_ptr(),
            side.as_bytes().as_ptr(),
        )
    }
}

/// A result's bytes, read through the pointer and length pair, then freed.
fn take(handle: u32) -> Vec<u8> {
    let (ptr, len) = (dit_result_ptr(handle), dit_result_len(handle));
    // SAFETY: the handle is live, so `ptr` addresses `len` bytes until it is freed.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
    assert_eq!(dit_result_free(handle), 1);
    assert_eq!(dit_last_error(), 0);
    bytes
}

type Records = Vec<(ObjectId, ObjectKind, Vec<u8>)>;

fn encode_pack(records: &Records) -> Vec<u8> {
    let mut pack = Vec::new();
    for (id, kind, body) in records {
        pack.extend_from_slice(id.as_bytes());
        pack.push(kind.as_byte());
        pack.extend_from_slice(&(body.len() as u32).to_le_bytes());
        pack.extend_from_slice(body);
    }
    pack
}

/// Every object a save's tree and side list reach.
fn records_of(store: &Store, save: &Save) -> Records {
    let (tree, side) = save.document().expect("a saved document");
    let mut ids = vec![*tree, *side];
    for part in read_tree_object(store, tree).unwrap().parts {
        for leaf in part.leaves {
            ids.push(leaf.object);
            let (kind, body) = store.get(&leaf.object).unwrap();
            if kind == ObjectKind::Chunked {
                ids.extend(
                    body.as_chunks::<ID_LEN>()
                        .0
                        .iter()
                        .copied()
                        .map(ObjectId::from_bytes),
                );
            }
        }
    }
    ids.into_iter()
        .map(|id| {
            let (kind, body) = store.get(&id).unwrap();
            (id, kind, body)
        })
        .collect()
}

/// The fixture recorded into a repo of its own copy of the project.
struct Recorded {
    _dir: tempfile::TempDir,
    save: Save,
    records: Records,
}

fn recorded() -> Recorded {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("Contract Fixtures Project");
    fs::create_dir(&project).unwrap();
    for entry in fs::read_dir(FIXTURE_PROJECT).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), project.join(entry.file_name())).unwrap();
    }
    let repo = Repo::init(&project, &Ableton).unwrap();
    let save = repo.record_save(&project.join(SET)).unwrap().unwrap();
    let save = repo.read_save(&save).unwrap();
    let records = records_of(repo.store(), &save);
    Recorded {
        _dir: dir,
        save,
        records,
    }
}

fn materialise_recorded(records: &Records, save: &Save) -> u32 {
    materialise_pack(ableton(), &encode_pack(records), save)
}

/// `materialise` of `save`'s tree and side list from `pack`.
fn materialise_pack(daw: u32, pack: &[u8], save: &Save) -> u32 {
    let (tree, side) = save.document().expect("a saved document");
    materialise(daw, pack, tree, side)
}

#[test]
fn parse_returns_the_set_meta_json_the_module_produces() {
    let xml = fixture_document();
    let handle = parse(ableton(), &xml);
    assert_ne!(handle, 0);
    let expected = serde_json::to_vec(&Ableton.parse(&xml).unwrap()).unwrap();
    assert_eq!(take(handle), expected);
}

#[test]
fn parse_of_a_document_the_module_rejects_is_error_malformed() {
    assert_eq!(parse(ableton(), b"not a set"), 0);
    assert_eq!(dit_last_error(), ErrorCode::Malformed as u32);
}

#[test]
fn materialise_of_a_stored_save_returns_the_original_document() {
    let Recorded { save, records, .. } = recorded();
    let handle = materialise_recorded(&records, &save);
    assert_ne!(handle, 0);
    assert_eq!(take(handle), fixture_document());
}

#[test]
fn a_truncated_pack_is_error_corrupt() {
    let Recorded { save, records, .. } = recorded();
    let pack = encode_pack(&records);
    for keep in [pack.len() - 1, pack.len() - 40, 20, 1] {
        assert_eq!(materialise_pack(ableton(), &pack[..keep], &save), 0);
        assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32, "kept {keep}");
    }
}

#[test]
fn a_record_whose_body_was_altered_is_error_corrupt() {
    let Recorded {
        save, mut records, ..
    } = recorded();
    let last = records.last_mut().unwrap();
    last.2.push(b'!');
    assert_eq!(materialise_recorded(&records, &save), 0);
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);
}

#[test]
fn a_record_of_an_unknown_kind_is_error_corrupt() {
    let Recorded { save, records, .. } = recorded();
    let mut pack = encode_pack(&records);
    pack[ID_LEN] = 0;
    assert_eq!(materialise_pack(ableton(), &pack, &save), 0);
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);
}

#[test]
fn an_object_missing_from_the_pack_is_error_corrupt() {
    let Recorded {
        save, mut records, ..
    } = recorded();
    records.retain(|(id, _, _)| Some(id) != save.side.as_ref());
    assert_eq!(materialise_recorded(&records, &save), 0);
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);
}

#[test]
fn a_repeated_record_is_read_once() {
    let Recorded {
        save, mut records, ..
    } = recorded();
    records.push(records[0].clone());
    assert_ne!(materialise_recorded(&records, &save), 0);
}

#[test]
fn an_unknown_daw_index_is_error_bad_argument() {
    let Recorded { save, records, .. } = recorded();
    let unknown = DAWS.all().len() as u32;
    assert_eq!(parse(unknown, &fixture_document()), 0);
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
    assert_eq!(materialise_pack(unknown, &encode_pack(&records), &save), 0);
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
}

#[test]
fn a_null_pointer_with_a_length_is_error_bad_argument() {
    let id = ObjectId::of(ObjectKind::Blob, b"");
    // SAFETY: every null pointer is refused before it is read.
    unsafe {
        assert_eq!(dit_parse(ableton(), std::ptr::null(), 8), 0);
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
        let ptr = id.as_bytes().as_ptr();
        assert_eq!(dit_materialise(ableton(), ptr, 0, std::ptr::null(), ptr), 0);
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
        assert_eq!(dit_materialise(ableton(), ptr, 0, ptr, std::ptr::null()), 0);
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
        assert_eq!(dit_materialise(ableton(), std::ptr::null(), 8, ptr, ptr), 0);
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
    }
}

#[test]
fn a_null_pointer_with_no_length_is_empty_input() {
    let id = ObjectId::of(ObjectKind::Blob, b"");
    let ptr = id.as_bytes().as_ptr();
    // SAFETY: a null pointer with length 0 is never read.
    unsafe {
        assert_eq!(dit_parse(ableton(), std::ptr::null(), 0), 0);
        assert_eq!(dit_last_error(), ErrorCode::Malformed as u32);
        assert_eq!(dit_materialise(ableton(), std::ptr::null(), 0, ptr, ptr), 0);
        assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);
    }
}

#[test]
fn an_unknown_or_freed_handle_is_error_bad_argument() {
    let handle = parse(ableton(), &fixture_document());
    assert_eq!(dit_result_free(handle), 1);
    for unknown in [handle, 0] {
        assert!(dit_result_ptr(unknown).is_null());
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
        assert_eq!(dit_result_len(unknown), 0);
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
        assert_eq!(dit_result_free(unknown), 0);
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
    }
}

#[test]
fn handles_are_never_zero_and_never_shared() {
    let xml = fixture_document();
    let (first, second) = (parse(ableton(), &xml), parse(ableton(), &xml));
    assert!(first != 0 && second != 0 && first != second);
    assert_eq!(dit_result_free(first), 1);
    assert_eq!(take(second), take(parse(ableton(), &xml)));
}

#[test]
fn alloc_hands_out_memory_the_host_can_fill_and_free() {
    let ptr = dit_alloc(64);
    assert!(!ptr.is_null());
    assert_eq!(dit_last_error(), 0);
    // SAFETY: `ptr` addresses 64 bytes `dit_alloc` reserved, and is freed once with the same size.
    unsafe {
        ptr.write_bytes(7, 64);
        assert_eq!(*ptr.add(63), 7);
        dit_free(ptr, 64);
    }
    assert_eq!(dit_last_error(), 0);
}

#[test]
fn alloc_of_nothing_or_of_more_than_memory_is_error_bad_argument() {
    assert!(dit_alloc(0).is_null());
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
    assert!(dit_alloc(usize::MAX).is_null());
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
}

#[test]
fn daw_and_store_errors_map_to_their_codes() {
    assert_eq!(
        ErrorCode::from(DawError::Malformed(String::new())),
        ErrorCode::Malformed
    );
    assert_eq!(
        ErrorCode::from(DawError::Corrupt(String::new())),
        ErrorCode::Corrupt
    );
    assert_eq!(
        ErrorCode::from(DawError::Unsupported),
        ErrorCode::Unsupported
    );
    assert_eq!(
        ErrorCode::from(StoreError::Malformed(String::new())),
        ErrorCode::Corrupt
    );
    assert_eq!(dit_abi_version(), ABI_VERSION);
}

#[allow(clippy::too_many_arguments)]
fn call_deep_diff(
    daw: u32,
    pack: &[u8],
    from_tree: &ObjectId,
    to_tree: &ObjectId,
    from_meta: Option<&[u8]>,
    to_meta: Option<&[u8]>,
    samples_replaced: Option<&[u8]>,
) -> u32 {
    let (fm_ptr, fm_len) = from_meta.map_or((std::ptr::null(), 0), |b| (b.as_ptr(), b.len()));
    let (tm_ptr, tm_len) = to_meta.map_or((std::ptr::null(), 0), |b| (b.as_ptr(), b.len()));
    let (sr_ptr, sr_len) =
        samples_replaced.map_or((std::ptr::null(), 0), |b| (b.as_ptr(), b.len()));
    // SAFETY: every non-null pointer references a live slice of its declared length.
    unsafe {
        dit_deep_diff(
            daw,
            pack.as_ptr(),
            pack.len(),
            from_tree.as_bytes().as_ptr(),
            to_tree.as_bytes().as_ptr(),
            fm_ptr,
            fm_len,
            tm_ptr,
            tm_len,
            sr_ptr,
            sr_len,
        )
    }
}

/// Only the Tree object and its `LeafKind::Text` leaves (and their chunks) — NEVER `LeafKind::Blob` leaves.
fn text_only_records_of(store: &Store, save: &Save) -> Records {
    let (tree, _) = save.document().expect("a saved document");
    let mut ids = vec![*tree];
    let mut blob_leaf_count = 0usize;
    for part in read_tree_object(store, tree).unwrap().parts {
        for leaf in part.leaves {
            if leaf.kind == LeafKind::Blob {
                blob_leaf_count += 1;
                continue;
            }
            ids.push(leaf.object);
            let (kind, body) = store.get(&leaf.object).unwrap();
            if kind == ObjectKind::Chunked {
                ids.extend(
                    body.as_chunks::<ID_LEN>()
                        .0
                        .iter()
                        .copied()
                        .map(ObjectId::from_bytes),
                );
            }
        }
    }
    assert!(
        blob_leaf_count > 0,
        "test fixture should contain at least one Blob leaf to prove it is omitted from the pack"
    );
    ids.into_iter()
        .map(|id| {
            let (kind, body) = store.get(&id).unwrap();
            (id, kind, body)
        })
        .collect()
}

#[test]
fn deep_diff_reads_only_trees_and_text_leaves_with_zero_blob_leaves_in_pack() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("Deep Project");
    fs::create_dir(&project).unwrap();
    let repo = Repo::init(&project, &Ableton).unwrap();
    let set_path = project.join("Song.als");

    let xml_before = br#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="12.0_12100">
  <LiveSet>
    <Locators><Locators>
      <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
      <Locator Id="1"><Time Value="64" /><Name Value="Chorus" /></Locator>
    </Locators></Locators>
    <Tracks>
      <MidiTrack Id="1">
        <Name><EffectiveName Value="Lead" /><UserName Value="Lead" /></Name>
        <DeviceChain>
          <Mixer>
            <Speaker><Manual Value="true" /></Speaker>
            <Volume><Manual Value="1.0" /></Volume>
            <Sends><TrackSendHolder Id="0"><Send><Manual Value="0.0" /></Send></TrackSendHolder></Sends>
          </Mixer>
          <Devices>
            <PluginDevice Id="10">
              <PluginDesc><Vst3PluginInfo Id="0"><Name Value="Serum 2" />
                <Preset><Vst3Preset Id=""><ProcessorState>AABBCCDD00112233</ProcessorState></Vst3Preset></Preset>
              </Vst3PluginInfo></PluginDesc>
            </PluginDevice>
          </Devices>
        </DeviceChain>
      </MidiTrack>
      <ReturnTrack Id="2">
        <Name><EffectiveName Value="A Reverb" /><UserName Value="A Reverb" /></Name>
      </ReturnTrack>
    </Tracks>
  </LiveSet>
</Ableton>"#;

    let xml_after = br#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="12.0_12100">
  <LiveSet>
    <Locators><Locators>
      <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
      <Locator Id="1"><Time Value="64" /><Name Value="Chorus" /></Locator>
    </Locators></Locators>
    <Tracks>
      <MidiTrack Id="1">
        <Name><EffectiveName Value="Lead" /><UserName Value="Lead" /></Name>
        <DeviceChain>
          <Mixer>
            <Speaker><Manual Value="false" /></Speaker>
            <Volume><Manual Value="0.501187" /></Volume>
            <Sends><TrackSendHolder Id="0"><Send><Manual Value="0.4" /></Send></TrackSendHolder></Sends>
          </Mixer>
          <Devices>
            <PluginDevice Id="10">
              <PluginDesc><Vst3PluginInfo Id="0"><Name Value="Serum 2" />
                <Preset><Vst3Preset Id=""><ProcessorState>FFEEDDCC99887766</ProcessorState></Vst3Preset></Preset>
              </Vst3PluginInfo></PluginDesc>
            </PluginDevice>
          </Devices>
        </DeviceChain>
      </MidiTrack>
      <ReturnTrack Id="2">
        <Name><EffectiveName Value="A Reverb" /><UserName Value="A Reverb" /></Name>
      </ReturnTrack>
    </Tracks>
  </LiveSet>
</Ableton>"#;

    fs::write(&set_path, Ableton.encode(xml_before).unwrap()).unwrap();
    let save_a_id = repo.record_save(&set_path).unwrap().unwrap();
    let save_a = repo.read_save(&save_a_id).unwrap();

    fs::write(&set_path, Ableton.encode(xml_after).unwrap()).unwrap();
    let save_b_id = repo.record_save(&set_path).unwrap().unwrap();
    let save_b = repo.read_save(&save_b_id).unwrap();

    let mut records = text_only_records_of(repo.store(), &save_a);
    records.extend(text_only_records_of(repo.store(), &save_b));
    let pack = encode_pack(&records);

    let from_meta = serde_json::to_vec(&save_a.meta).unwrap();
    let to_meta = serde_json::to_vec(&save_b.meta).unwrap();
    let samples = serde_json::to_vec(&vec!["kick.wav"]).unwrap();

    let handle = call_deep_diff(
        ableton(),
        &pack,
        save_a.tree.as_ref().unwrap(),
        save_b.tree.as_ref().unwrap(),
        Some(&from_meta),
        Some(&to_meta),
        Some(&samples),
    );
    assert_ne!(handle, 0);
    let diff: DeepDiff = serde_json::from_slice(&take(handle)).unwrap();
    assert!(!diff.truncated);
    assert_eq!(diff.samples_replaced, vec!["kick.wav"]);
    assert_eq!(diff.tracks.len(), 1);
    let track = &diff.tracks[0];
    assert_eq!(track.name, "Lead");
    assert_eq!(track.status, DeepChangeStatus::Changed);
    let mixer = track.mixer.as_ref().unwrap();
    assert_eq!(mixer.volume_db.as_ref().unwrap().from, Some(0.0));
    assert_eq!(mixer.volume_db.as_ref().unwrap().to, Some(-6.0));
    assert_eq!(mixer.muted.as_ref().unwrap().to, Some(true));
    assert_eq!(mixer.sends[0].target, "A Reverb");
    assert_eq!(track.devices.len(), 1);
    assert_eq!(track.devices[0].name, "Serum 2");
    assert!(track.devices[0].is_plugin);
    assert!(track.devices[0].blob_changed);

    // Optional arguments omitted (null + 0) also work.
    let handle_no_meta = call_deep_diff(
        ableton(),
        &pack,
        save_a.tree.as_ref().unwrap(),
        save_b.tree.as_ref().unwrap(),
        None,
        None,
        None,
    );
    assert_ne!(handle_no_meta, 0);
    let diff_no_meta: DeepDiff = serde_json::from_slice(&take(handle_no_meta)).unwrap();
    assert_eq!(diff_no_meta.tracks.len(), 1);
    assert_eq!(diff_no_meta.tracks[0].name, "MidiTrack 1");
    assert!(diff_no_meta.samples_replaced.is_empty());
}

#[test]
fn deep_diff_reports_error_codes_for_invalid_inputs() {
    let id = ObjectId::of(ObjectKind::Tree, b"absent");
    let bad_json = b"{not json";

    // Malformed metadata JSON.
    assert_eq!(
        call_deep_diff(ableton(), &[], &id, &id, Some(bad_json), None, None),
        0
    );
    assert_eq!(dit_last_error(), ErrorCode::Malformed as u32);

    // Missing tree in pack -> Corrupt.
    assert_eq!(
        call_deep_diff(ableton(), &[], &id, &id, None, None, None),
        0
    );
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);

    // Unknown DAW index -> BadArgument.
    let unknown = DAWS.all().len() as u32;
    assert_eq!(call_deep_diff(unknown, &[], &id, &id, None, None, None), 0);
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);

    // Null tree id pointer -> BadArgument.
    // SAFETY: null pointers are rejected before reading.
    unsafe {
        assert_eq!(
            dit_deep_diff(
                ableton(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                id.as_bytes().as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
            ),
            0
        );
        assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
    }
}

#[test]
fn dit_free_preserves_last_error_and_daw_index_resolves_registered_daws() {
    let buf = dit_alloc(16);
    assert!(!buf.is_null());
    // Trigger a Malformed error, then free `buf` BEFORE reading `dit_last_error()`.
    let bad = b"not xml";
    // SAFETY: `bad` is valid for reads of `bad.len()`.
    assert_eq!(unsafe { dit_parse(ableton(), bad.as_ptr(), bad.len()) }, 0);
    // SAFETY: `buf` came from `dit_alloc(16)`.
    unsafe { dit_free(buf, 16) };
    assert_eq!(
        dit_last_error(),
        ErrorCode::Malformed as u32,
        "dit_free must not clear LAST_ERROR"
    );

    // Dynamic DAW index lookup matches registry order and rejects unknown names.
    let name = b"ableton";
    // SAFETY: `name` is valid for reads of `name.len()`.
    assert_eq!(
        unsafe { dit_daw_index(name.as_ptr(), name.len()) },
        ableton() as i32
    );
    let missing = b"nonexistent-daw";
    // SAFETY: `missing` is valid for reads of `missing.len()`.
    assert_eq!(
        unsafe { dit_daw_index(missing.as_ptr(), missing.len()) },
        -1
    );
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
}

#[test]
fn deep_diff_suppresses_volatile_blob_changes_when_meta_blob_digests_match() {
    use dit_core::{LeafEntry, PartEntry, PartKind, TreeObject, encode_tree};
    use std::collections::BTreeMap;

    let head = b"<AudioTrack Id=\"1\"><Name><EffectiveName Value=\"Synth\"/></Name><DeviceChain><DeviceChain><Devices><PluginDevice><PluginDesc><Vst3PluginInfo><Name Value=\"Serum\"/></Vst3PluginInfo></PluginDesc><ControllerState>";
    let tail =
        b"</ControllerState></PluginDevice></Devices></DeviceChain></DeviceChain></AudioTrack>";
    let head_id = ObjectId::of(ObjectKind::Blob, head);
    let tail_id = ObjectId::of(ObjectKind::Blob, tail);
    let blob_a = ObjectId::of(ObjectKind::Blob, b"volatile-blob-a");
    let blob_b = ObjectId::of(ObjectKind::Blob, b"volatile-blob-b");

    let make_tree = |blob_id: ObjectId| {
        let tree = TreeObject {
            parts: vec![PartEntry {
                kind: PartKind::Track,
                tag: Some("AudioTrack".into()),
                id: Some("1".into()),
                leaves: vec![
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: None,
                        object: head_id,
                    },
                    LeafEntry {
                        kind: LeafKind::Blob,
                        tag: Some("ControllerState".into()),
                        object: blob_id,
                    },
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: None,
                        object: tail_id,
                    },
                ],
            }],
        };
        let body = encode_tree(&tree);
        (ObjectId::of(ObjectKind::Tree, &body), body)
    };

    let (tree_a_id, tree_a_body) = make_tree(blob_a);
    let (tree_b_id, tree_b_body) = make_tree(blob_b);
    // Pack contains ONLY trees and text leaves (ZERO Blob leaf objects).
    let pack = encode_pack(&vec![
        (tree_a_id, ObjectKind::Tree, tree_a_body),
        (tree_b_id, ObjectKind::Tree, tree_b_body),
        (head_id, ObjectKind::Blob, head.to_vec()),
        (tail_id, ObjectKind::Blob, tail.to_vec()),
    ]);

    let shared_digest = "a".repeat(64);
    let from_meta = SetMeta {
        blob_digests: Some(BTreeMap::from([(
            blob_a.to_string(),
            shared_digest.clone(),
        )])),
        ..SetMeta::default()
    };
    let to_meta = SetMeta {
        blob_digests: Some(BTreeMap::from([(blob_b.to_string(), shared_digest)])),
        ..SetMeta::default()
    };
    let from_json = serde_json::to_vec(&from_meta).unwrap();
    let to_json = serde_json::to_vec(&to_meta).unwrap();

    let handle = call_deep_diff(
        ableton(),
        &pack,
        &tree_a_id,
        &tree_b_id,
        Some(&from_json),
        Some(&to_json),
        None,
    );
    assert_ne!(handle, 0);
    let diff: dit_core::DeepDiff = serde_json::from_slice(&take(handle)).unwrap();
    assert!(
        diff.tracks.is_empty(),
        "matching normalized blob_digests must suppress volatile plugin diff in dit.wasm: {diff:?}"
    );
}

#[test]
fn object_id_and_pack_builder_round_trip_with_materialise() {
    let body = b"hello world";
    // SAFETY: `body` is valid for reads of `body.len()`.
    let id_handle = unsafe { dit_object_id(ObjectKind::Blob.as_byte(), body.as_ptr(), body.len()) };
    assert_ne!(id_handle, 0);
    assert_eq!(
        take(id_handle),
        ObjectId::of(ObjectKind::Blob, body).as_bytes()
    );

    // Invalid kind -> BadArgument.
    // SAFETY: `body` is valid for reads of `body.len()`.
    assert_eq!(unsafe { dit_object_id(0, body.as_ptr(), body.len()) }, 0);
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);

    // Pack builder with explicit and auto-computed ids matches `encode_pack`.
    let Recorded { save, records, .. } = recorded();
    let builder = dit_pack_new();
    assert_ne!(builder, 0);
    for (i, (id, kind, rec_body)) in records.iter().enumerate() {
        let id_ptr = if i % 2 == 0 {
            id.as_bytes().as_ptr()
        } else {
            std::ptr::null()
        };
        // SAFETY: `id_ptr` is null or 32 bytes; `rec_body` is valid for `rec_body.len()`.
        let ok = unsafe {
            dit_pack_push(
                builder,
                id_ptr,
                kind.as_byte(),
                rec_body.as_ptr(),
                rec_body.len(),
            )
        };
        assert_eq!(ok, 1);
    }
    let pack_handle = dit_pack_finish(builder);
    assert_ne!(pack_handle, 0);
    let built_pack = take(pack_handle);
    assert_eq!(built_pack, encode_pack(&records));
    let mat_handle = materialise_pack(ableton(), &built_pack, &save);
    assert_ne!(mat_handle, 0);
    assert_eq!(take(mat_handle), fixture_document());

    // Finished builder handle is consumed; double finish or free fails with BadArgument.
    assert_eq!(dit_pack_finish(builder), 0);
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);
    assert_eq!(dit_pack_free(builder), 0);
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);

    // Discarding an unfinished builder frees cleanly.
    let abandoned = dit_pack_new();
    assert_eq!(dit_pack_free(abandoned), 1);
    assert_eq!(dit_last_error(), 0);
}

#[test]
fn pack_record_header_encode_and_decode_round_trip() {
    let id = ObjectId::of(ObjectKind::Save, b"payload");
    // SAFETY: `id` is 32 readable bytes.
    let handle =
        unsafe { dit_pack_record_header(id.as_bytes().as_ptr(), ObjectKind::Save.as_byte(), 1234) };
    assert_ne!(handle, 0);
    let mut header = take(handle);
    assert_eq!(header.len(), dit_core::PACK_HEADER_LEN);

    // SAFETY: `header` is valid for reads of `header.len()`.
    let dec_handle = unsafe { dit_decode_pack_header(header.as_ptr(), header.len()) };
    assert_ne!(dec_handle, 0);
    let decoded: serde_json::Value = serde_json::from_slice(&take(dec_handle)).unwrap();
    assert_eq!(
        decoded,
        serde_json::json!({
            "hash": id.to_string(),
            "kind": 4,
            "validKind": true,
            "length": 1234,
        })
    );

    // Unknown kind byte decodes with `validKind: false` while encode rejects it.
    header[ID_LEN] = 6;
    // SAFETY: `header` is valid for reads of `header.len()`.
    let unknown_handle = unsafe { dit_decode_pack_header(header.as_ptr(), header.len()) };
    assert_ne!(unknown_handle, 0);
    let unknown: serde_json::Value = serde_json::from_slice(&take(unknown_handle)).unwrap();
    assert_eq!(unknown["kind"], 6);
    assert_eq!(unknown["validKind"], false);

    // SAFETY: `id` is 32 readable bytes.
    assert_eq!(
        unsafe { dit_pack_record_header(id.as_bytes().as_ptr(), 6, 10) },
        0
    );
    assert_eq!(dit_last_error(), ErrorCode::BadArgument as u32);

    // Short header -> Corrupt.
    // SAFETY: `header` is valid for reads of 10 bytes.
    assert_eq!(unsafe { dit_decode_pack_header(header.as_ptr(), 10) }, 0);
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);
}

#[test]
fn tree_and_chunked_encode_decode_exports_round_trip() {
    let text_a = ObjectId::of(ObjectKind::Blob, b"<LiveSet/>");
    let blob_a = ObjectId::of(ObjectKind::Blob, b"opaque");
    let text_b = ObjectId::of(ObjectKind::Blob, b"<MidiTrack/>");

    let spec = serde_json::to_vec(&serde_json::json!({
        "parts": [
            { "kind": "gap", "leaves": [{ "kind": "text", "object": text_a.to_string() }] },
            {
                "kind": "track",
                "tag": "MidiTrack",
                "id": "1",
                "leaves": [
                    { "kind": "blob", "tag": "ProcessorState", "object": blob_a.to_string() },
                    { "kind": "text", "object": text_b.to_string() }
                ]
            }
        ]
    }))
    .unwrap();

    // SAFETY: `spec` is valid for reads of `spec.len()`.
    let tree_handle = unsafe { dit_encode_tree(spec.as_ptr(), spec.len()) };
    assert_ne!(tree_handle, 0);
    let tree_bytes = take(tree_handle);

    // SAFETY: `tree_bytes` is valid for reads of `tree_bytes.len()`.
    let leaves_handle =
        unsafe { dit_decode_tree_text_leaves(tree_bytes.as_ptr(), tree_bytes.len()) };
    assert_ne!(leaves_handle, 0);
    let leaf_ids: Vec<String> = serde_json::from_slice(&take(leaves_handle)).unwrap();
    assert_eq!(leaf_ids, vec![text_a.to_string(), text_b.to_string()]);

    // Truncated tree -> Corrupt.
    // SAFETY: empty slice with null pointer.
    assert_eq!(
        unsafe { dit_decode_tree_text_leaves(std::ptr::null(), 0) },
        0
    );
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);

    // Chunked encode/decode round-trip.
    let chunk_ids_json = serde_json::to_vec(&vec![text_a.to_string(), text_b.to_string()]).unwrap();
    // SAFETY: `chunk_ids_json` is valid for reads of its length.
    let enc_chunked = unsafe { dit_encode_chunked(chunk_ids_json.as_ptr(), chunk_ids_json.len()) };
    assert_ne!(enc_chunked, 0);
    let chunked_body = take(enc_chunked);
    assert_eq!(chunked_body.len(), 64);

    // SAFETY: `chunked_body` is valid for reads of its length.
    let dec_chunked = unsafe { dit_decode_chunked(chunked_body.as_ptr(), chunked_body.len()) };
    assert_ne!(dec_chunked, 0);
    let decoded_ids: Vec<String> = serde_json::from_slice(&take(dec_chunked)).unwrap();
    assert_eq!(decoded_ids, vec![text_a.to_string(), text_b.to_string()]);

    // Bad length -> Corrupt.
    // SAFETY: `chunked_body` has >= 31 bytes.
    assert_eq!(unsafe { dit_decode_chunked(chunked_body.as_ptr(), 31) }, 0);
    assert_eq!(dit_last_error(), ErrorCode::Corrupt as u32);
}

#[test]
fn replaced_samples_export_matches_dit_core() {
    let h1 = ObjectId::of(ObjectKind::Blob, b"v1").to_string();
    let h2 = ObjectId::of(ObjectKind::Blob, b"v2").to_string();
    let earlier = serde_json::to_vec(&serde_json::json!([
        { "path": "/p/Samples/kick.wav", "kind": "project", "relative": "Samples/kick.wav", "object": h1, "size": 2 },
        { "path": "/p/Samples/snare.wav", "kind": "project", "relative": "Samples/snare.wav", "object": null, "size": null }
    ]))
    .unwrap();
    let later = serde_json::to_vec(&serde_json::json!([
        { "path": "/p/Samples/kick.wav", "kind": "project", "relative": "Samples/kick.wav", "object": h2, "size": 2 },
        { "path": "/p/Samples/snare.wav", "kind": "project", "relative": "Samples/snare.wav", "object": h1, "size": 2 }
    ]))
    .unwrap();

    // SAFETY: both slices are valid for their lengths.
    let handle = unsafe {
        dit_replaced_samples(earlier.as_ptr(), earlier.len(), later.as_ptr(), later.len())
    };
    assert_ne!(handle, 0);
    let names: Vec<String> = serde_json::from_slice(&take(handle)).unwrap();
    assert_eq!(names, vec!["kick.wav", "snare.wav"]);

    // Empty inputs yield empty list.
    // SAFETY: null pointers with zero lengths.
    let empty = unsafe { dit_replaced_samples(std::ptr::null(), 0, std::ptr::null(), 0) };
    assert_ne!(empty, 0);
    let empty_names: Vec<String> = serde_json::from_slice(&take(empty)).unwrap();
    assert!(empty_names.is_empty());

    // Malformed JSON -> Malformed.
    let bad = b"not json";
    // SAFETY: `bad` is valid for reads of its length.
    assert_eq!(
        unsafe { dit_replaced_samples(bad.as_ptr(), bad.len(), std::ptr::null(), 0) },
        0
    );
    assert_eq!(dit_last_error(), ErrorCode::Malformed as u32);
}

#[test]
fn arrangement_of_a_stored_save_names_masked_tracks_from_its_meta() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("Map Project");
    fs::create_dir(&project).unwrap();
    let repo = Repo::init(&project, &Ableton).unwrap();
    let set_path = project.join("Song.als");
    let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="12.0_12100">
  <LiveSet>
    <Tracks>
      <MidiTrack Id="1">
        <Name><EffectiveName Value="Lead" /><UserName Value="" /></Name>
        <DeviceChain>
          <MainSequencer><ClipTimeable><ArrangerAutomation><Events>
            <MidiClip Id="0" Time="4"><CurrentStart Value="4" /><CurrentEnd Value="12" /></MidiClip>
          </Events></ArrangerAutomation></ClipTimeable></MainSequencer>
          <Devices>
            <PluginDevice Id="10"><ProcessorState>AABBCCDD00112233</ProcessorState></PluginDevice>
          </Devices>
        </DeviceChain>
      </MidiTrack>
    </Tracks>
  </LiveSet>
</Ableton>"#;
    fs::write(&set_path, Ableton.encode(xml).unwrap()).unwrap();
    let save = repo.record_save(&set_path).unwrap().unwrap();
    let save = repo.read_save(&save).unwrap();
    let pack = encode_pack(&text_only_records_of(repo.store(), &save));
    let meta = serde_json::to_vec(&save.meta).unwrap();
    let tree = save.tree.as_ref().unwrap();

    // SAFETY: every pointer references a live slice of its declared length.
    let handle = unsafe {
        dit_arrangement(
            ableton(),
            pack.as_ptr(),
            pack.len(),
            tree.as_bytes().as_ptr(),
            meta.as_ptr(),
            meta.len(),
        )
    };
    assert_ne!(handle, 0);
    let map: Arrangement = serde_json::from_slice(&take(handle)).unwrap();
    assert_eq!(map.tracks[0].name, "Lead");
    assert_eq!(map.length_beats, 12.0);
}
