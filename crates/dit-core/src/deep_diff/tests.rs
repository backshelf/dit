use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::*;
use crate::daw::{Backup, DawError};
use crate::meta::{SetStructure, StructureTrack};
use crate::store::{LeafEntry, ObjectKind, TreeObject, encode_tree};
use crate::tree::Tree;

/// In-memory object reader that records every `get` call and panics if any
/// forbidden (`LeafKind::Blob`) object id is ever requested.
struct SpyObjects {
    objects: HashMap<ObjectId, (ObjectKind, Vec<u8>)>,
    forbidden_blobs: HashSet<ObjectId>,
    reads: RefCell<Vec<ObjectId>>,
}

impl SpyObjects {
    fn new() -> Self {
        Self {
            objects: HashMap::new(),
            forbidden_blobs: HashSet::new(),
            reads: RefCell::new(Vec::new()),
        }
    }

    fn put_text(&mut self, bytes: &[u8]) -> ObjectId {
        let id = ObjectId::of(ObjectKind::Blob, bytes);
        self.objects.insert(id, (ObjectKind::Blob, bytes.to_vec()));
        id
    }

    fn register_forbidden_blob(&mut self, bytes: &[u8]) -> ObjectId {
        let id = ObjectId::of(ObjectKind::Blob, bytes);
        self.forbidden_blobs.insert(id);
        id
    }

    fn put_tree(&mut self, tree: &TreeObject) -> ObjectId {
        let bytes = encode_tree(tree);
        let id = ObjectId::of(ObjectKind::Tree, &bytes);
        self.objects.insert(id, (ObjectKind::Tree, bytes));
        id
    }
}

impl ObjectRead for SpyObjects {
    fn get(&self, id: &ObjectId) -> Result<(ObjectKind, Vec<u8>), StoreError> {
        assert!(
            !self.forbidden_blobs.contains(id),
            "deep_diff must NEVER read a LeafKind::Blob object ({id})"
        );
        self.reads.borrow_mut().push(*id);
        self.objects
            .get(id)
            .cloned()
            .ok_or(StoreError::Missing(*id))
    }
}

/// Minimal test DAW that echoes received before/after byte strings into device blob changes
/// and extracts locators from `LOC=<beat>:<name>` lines.
struct StubDaw;

impl Daw for StubDaw {
    fn id(&self) -> &'static str {
        "stub"
    }
    fn display_name(&self) -> &'static str {
        "Stub"
    }
    fn section_display_name(&self, tag: &str) -> Option<&'static str> {
        match tag {
            "MainTrack" => Some("Main track"),
            "Scenes" => Some("Scenes"),
            _ => None,
        }
    }
    fn set_extensions(&self) -> &'static [&'static str] {
        &["stub"]
    }
    fn managed_subfolders(&self) -> &'static [&'static str] {
        &[]
    }
    fn is_project_folder(&self, _: &Path) -> bool {
        false
    }
    fn find_sets(&self, _: &Path) -> std::io::Result<Vec<PathBuf>> {
        Ok(vec![])
    }
    fn decode(&self, _: &[u8]) -> Result<Vec<u8>, DawError> {
        Err(DawError::Unsupported)
    }
    fn encode(&self, _: &[u8]) -> Result<Vec<u8>, DawError> {
        Err(DawError::Unsupported)
    }
    fn split(&self, _: &[u8]) -> Result<Tree, DawError> {
        Err(DawError::Unsupported)
    }
    fn mask(&self, text: &[u8], _: &mut Vec<String>) -> Vec<u8> {
        text.to_vec()
    }
    fn unmask(&self, _: &[u8], _: &[String]) -> Result<(Vec<u8>, usize), DawError> {
        Err(DawError::Unsupported)
    }
    fn parse(&self, _: &[u8]) -> Result<SetMeta, DawError> {
        Err(DawError::Unsupported)
    }
    fn list_backups(&self, _: &Path) -> std::io::Result<Vec<Backup>> {
        Ok(vec![])
    }
    fn extract_locators(&self, gap_text: &[u8]) -> Vec<(f64, String)> {
        let text = std::str::from_utf8(gap_text).unwrap_or("");
        let mut out = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("LOC=")
                && let Some((beat, name)) = rest.split_once(':')
                && let Ok(beat) = beat.parse::<f64>()
            {
                out.push((beat, name.to_string()));
            }
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }
    fn diff_part(
        &self,
        tag: Option<&str>,
        before: &[u8],
        after: &[u8],
        context: &PartDiffContext,
    ) -> DeepPartDiff {
        let before_s = std::str::from_utf8(before).unwrap_or("");
        let after_s = std::str::from_utf8(after).unwrap_or("");
        let mut part = DeepPartDiff::default();
        if before_s != after_s && (before_s.contains("blob:") || after_s.contains("blob:")) {
            part.devices.push(DeepDeviceDiff {
                name: "Serum 2".to_string(),
                tag: "PluginDevice".to_string(),
                status: DeepChangeStatus::Changed,
                is_plugin: true,
                bypassed: None,
                params: Vec::new(),
                more_params_count: None,
                blob_changed: true,
                rack_changed: false,
            });
        }
        if let Some(target) = context.return_names.first()
            && after_s.contains("SEND")
        {
            part.mixer = Some(DeepMixerDiff {
                volume_db: None,
                pan: None,
                pan_display: None,
                muted: None,
                sends: vec![DeepSendDiff {
                    target: target.clone(),
                    from_db: None,
                    to_db: Some(-6.0),
                }],
            });
        }
        if let Some((_, loc)) = context.locators.first()
            && after_s.contains("CLIP")
        {
            part.clips.push(DeepClipDiff {
                kind: DeepClipKind::Midi,
                name: "Lead".to_string(),
                status: DeepChangeStatus::Added,
                sample_name: None,
                bar_range: Some([1.0, 5.0]),
                locator: Some(loc.clone()),
                disabled: None,
                content_changed: false,
                midi_summary: Some(DeepMidiSummary {
                    note_count_before: 0,
                    note_count_after: 4,
                    min_key: Some(60),
                    max_key: Some(67),
                    min_key_name: Some("C3".into()),
                    max_key_name: Some("G3".into()),
                    max_polyphony: 3,
                }),
            });
        }
        if tag == Some("Scenes") && before_s != after_s {
            part.details.push("added scene \"Chorus\"".to_string());
        }
        part
    }
}

#[test]
fn never_reads_blob_leaves_and_substitutes_blob_markers() {
    let mut store = SpyObjects::new();
    let gap_text = store.put_text(b"LOC=0:Intro\nLOC=64:Chorus\n");
    let track_prefix = store.put_text(b"<AudioTrack><ProcessorState>");
    let track_suffix = store.put_text(b"</ProcessorState>SEND CLIP</AudioTrack>");
    let blob_before = store.register_forbidden_blob(b"opaque-plugin-state-v1");
    let blob_after = store.register_forbidden_blob(b"opaque-plugin-state-v2");

    let from_tree = store.put_tree(&TreeObject {
        parts: vec![
            PartEntry {
                kind: PartKind::Gap,
                tag: None,
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: gap_text,
                }],
            },
            PartEntry {
                kind: PartKind::Track,
                tag: Some("AudioTrack".into()),
                id: Some("1".into()),
                leaves: vec![
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: None,
                        object: track_prefix,
                    },
                    LeafEntry {
                        kind: LeafKind::Blob,
                        tag: Some("ProcessorState".into()),
                        object: blob_before,
                    },
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: None,
                        object: track_suffix,
                    },
                ],
            },
        ],
    });
    let to_tree = store.put_tree(&TreeObject {
        parts: vec![
            PartEntry {
                kind: PartKind::Gap,
                tag: None,
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: gap_text,
                }],
            },
            PartEntry {
                kind: PartKind::Track,
                tag: Some("AudioTrack".into()),
                id: Some("1".into()),
                leaves: vec![
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: None,
                        object: track_prefix,
                    },
                    LeafEntry {
                        kind: LeafKind::Blob,
                        tag: Some("ProcessorState".into()),
                        object: blob_after,
                    },
                    LeafEntry {
                        kind: LeafKind::Text,
                        tag: None,
                        object: track_suffix,
                    },
                ],
            },
        ],
    });

    let meta = SetMeta {
        time_signature: Some("4/4".into()),
        structure: Some(SetStructure {
            tracks: vec![
                StructureTrack {
                    kind: TrackKind::Group,
                    name: "SYNTHS".into(),
                    devices: vec![],
                    id: Some(10),
                    group_id: None,
                    color: None,
                },
                StructureTrack {
                    kind: TrackKind::Audio,
                    name: "Lead".into(),
                    devices: vec!["Serum 2".into()],
                    id: Some(1),
                    group_id: Some(10),
                    color: None,
                },
                StructureTrack {
                    kind: TrackKind::Return,
                    name: "A Reverb".into(),
                    devices: vec![],
                    id: Some(20),
                    group_id: None,
                    color: None,
                },
            ],
            clips: None,
            scenes: None,
            plugins: None,
            truncated: None,
        }),
        ..SetMeta::default()
    };

    let diff = deep_diff(
        &store,
        &StubDaw,
        from_tree,
        Some(&meta),
        to_tree,
        Some(&meta),
        vec!["kick.wav".into()],
    )
    .unwrap();

    assert!(!diff.truncated);
    assert_eq!(diff.samples_replaced, vec!["kick.wav"]);
    assert_eq!(diff.tracks.len(), 1);
    let track = &diff.tracks[0];
    assert_eq!(track.id, Some(1));
    assert_eq!(track.name, "Lead");
    assert_eq!(track.kind, TrackKind::Audio);
    assert_eq!(track.status, DeepChangeStatus::Changed);
    assert_eq!(track.group_path, vec!["SYNTHS"]);
    assert!(track.devices[0].blob_changed);
    assert_eq!(track.mixer.as_ref().unwrap().sends[0].target, "A Reverb");
    assert_eq!(track.clips[0].locator.as_deref(), Some("Intro"));

    // Confirm zero blob reads happened.
    let reads = store.reads.borrow();
    assert!(!reads.contains(&blob_before));
    assert!(!reads.contains(&blob_after));
}

#[test]
fn sets_truncated_when_track_cap_is_exceeded() {
    let mut store = SpyObjects::new();
    let text = store.put_text(b"<AudioTrack/>");
    let from_tree = store.put_tree(&TreeObject { parts: vec![] });
    let parts = (0..=MAX_DEEP_TRACKS)
        .map(|i| PartEntry {
            kind: PartKind::Track,
            tag: Some("AudioTrack".into()),
            id: Some(i.to_string()),
            leaves: vec![LeafEntry {
                kind: LeafKind::Text,
                tag: None,
                object: text,
            }],
        })
        .collect();
    let to_tree = store.put_tree(&TreeObject { parts });

    let diff = deep_diff(&store, &StubDaw, from_tree, None, to_tree, None, vec![]).unwrap();
    assert!(diff.truncated);
    assert_eq!(diff.tracks.len(), MAX_DEEP_TRACKS);
}

#[test]
fn json_serialization_matches_frozen_camel_case_contract() {
    let diff = DeepDiff {
        tracks: vec![DeepTrackDiff {
            id: Some(7),
            name: "Lead".into(),
            previous_name: Some("Synth 1".into()),
            kind: TrackKind::Midi,
            status: DeepChangeStatus::Changed,
            group_path: vec!["SYNTHS".into()],
            mixer: Some(DeepMixerDiff {
                volume_db: Some(DeepValueChange {
                    from: Some(0.0),
                    to: Some(-6.0),
                }),
                pan: Some(DeepValueChange {
                    from: Some(0.0),
                    to: Some(0.5),
                }),
                pan_display: Some(DeepValueChange {
                    from: Some("C".into()),
                    to: Some("25R".into()),
                }),
                muted: Some(DeepValueChange {
                    from: Some(false),
                    to: Some(true),
                }),
                sends: vec![DeepSendDiff {
                    target: "A Reverb".into(),
                    from_db: None,
                    to_db: Some(-8.0),
                }],
            }),
            routing: Some(DeepRoutingDiff {
                input: Some(DeepValueChange {
                    from: Some("All Ins".into()),
                    to: Some("Ext. In".into()),
                }),
                output: None,
            }),
            frozen: Some(DeepValueChange {
                from: Some(false),
                to: Some(true),
            }),
            devices: vec![DeepDeviceDiff {
                name: "EQ Eight".into(),
                tag: "Eq8".into(),
                status: DeepChangeStatus::Changed,
                is_plugin: false,
                bypassed: Some(DeepValueChange {
                    from: Some(false),
                    to: Some(true),
                }),
                params: vec![DeepDeviceParamDiff {
                    name: "Band 1 Freq".into(),
                    from: Some("100".into()),
                    to: Some("250".into()),
                }],
                more_params_count: Some(2),
                blob_changed: false,
                rack_changed: false,
            }],
            clips: vec![DeepClipDiff {
                kind: DeepClipKind::Midi,
                name: "Chorus Chords".into(),
                status: DeepChangeStatus::Changed,
                sample_name: None,
                bar_range: Some([17.0, 21.0]),
                locator: Some("Chorus".into()),
                disabled: Some(DeepValueChange {
                    from: Some(false),
                    to: Some(true),
                }),
                content_changed: true,
                midi_summary: Some(DeepMidiSummary {
                    note_count_before: 1,
                    note_count_after: 3,
                    min_key: Some(60),
                    max_key: Some(67),
                    min_key_name: Some("C3".into()),
                    max_key_name: Some("G3".into()),
                    max_polyphony: 3,
                }),
            }],
            automation: vec![DeepAutomationDiff {
                target: "Volume".into(),
                status: DeepChangeStatus::Changed,
            }],
        }],
        sections: vec![DeepSectionDiff {
            tag: "MainTrack".into(),
            display_name: Some("Main track".into()),
            status: DeepChangeStatus::Changed,
            mixer: None,
            devices: vec![],
            automation: vec![],
            details: vec![],
        }],
        samples_replaced: vec!["kick.wav".into()],
        truncated: false,
    };

    let expected = json!({
        "tracks": [{
            "id": 7,
            "name": "Lead",
            "previousName": "Synth 1",
            "kind": "midi",
            "status": "changed",
            "groupPath": ["SYNTHS"],
            "mixer": {
                "volumeDb": { "from": 0.0, "to": -6.0 },
                "pan": { "from": 0.0, "to": 0.5 },
                "panDisplay": { "from": "C", "to": "25R" },
                "muted": { "from": false, "to": true },
                "sends": [{ "target": "A Reverb", "fromDb": null, "toDb": -8.0 }]
            },
            "routing": {
                "input": { "from": "All Ins", "to": "Ext. In" }
            },
            "frozen": { "from": false, "to": true },
            "devices": [{
                "name": "EQ Eight",
                "tag": "Eq8",
                "status": "changed",
                "isPlugin": false,
                "bypassed": { "from": false, "to": true },
                "params": [{ "name": "Band 1 Freq", "from": "100", "to": "250" }],
                "moreParamsCount": 2,
                "blobChanged": false,
                "rackChanged": false
            }],
            "clips": [{
                "kind": "midi",
                "name": "Chorus Chords",
                "status": "changed",
                "barRange": [17.0, 21.0],
                "locator": "Chorus",
                "disabled": { "from": false, "to": true },
                "contentChanged": true,
                "midiSummary": {
                    "noteCountBefore": 1,
                    "noteCountAfter": 3,
                    "minKey": 60,
                    "maxKey": 67,
                    "minKeyName": "C3",
                    "maxKeyName": "G3",
                    "maxPolyphony": 3
                }
            }],
            "automation": [{ "target": "Volume", "status": "changed" }]
        }],
        "sections": [{
            "tag": "MainTrack",
            "displayName": "Main track",
            "status": "changed",
            "devices": [],
            "automation": [],
            "details": []
        }],
        "samplesReplaced": ["kick.wav"],
        "truncated": false
    });

    let value = serde_json::to_value(&diff).unwrap();
    assert_eq!(value, expected);
    let roundtrip: DeepDiff = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, diff);
}

#[test]
fn populates_section_display_names_from_daw_for_changed_and_removed_sections() {
    let mut store = SpyObjects::new();
    let before_main = store.put_text(b"<MainTrack>a</MainTrack>");
    let after_main = store.put_text(b"<MainTrack>b</MainTrack>");
    let removed_scenes = store.put_text(b"<Scenes>old</Scenes>");
    let unknown_before = store.put_text(b"<CustomSection>1</CustomSection>");
    let unknown_after = store.put_text(b"<CustomSection>2</CustomSection>");

    let from_tree = store.put_tree(&TreeObject {
        parts: vec![
            PartEntry {
                kind: PartKind::Section,
                tag: Some("MainTrack".into()),
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: before_main,
                }],
            },
            PartEntry {
                kind: PartKind::Section,
                tag: Some("Scenes".into()),
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: removed_scenes,
                }],
            },
            PartEntry {
                kind: PartKind::Section,
                tag: Some("CustomSection".into()),
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: unknown_before,
                }],
            },
        ],
    });
    let to_tree = store.put_tree(&TreeObject {
        parts: vec![
            PartEntry {
                kind: PartKind::Section,
                tag: Some("MainTrack".into()),
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: after_main,
                }],
            },
            PartEntry {
                kind: PartKind::Section,
                tag: Some("CustomSection".into()),
                id: None,
                leaves: vec![LeafEntry {
                    kind: LeafKind::Text,
                    tag: None,
                    object: unknown_after,
                }],
            },
        ],
    });

    let diff = deep_diff(&store, &StubDaw, from_tree, None, to_tree, None, vec![]).unwrap();
    assert_eq!(diff.sections.len(), 3);
    assert_eq!(diff.sections[0].tag, "MainTrack");
    assert_eq!(diff.sections[0].display_name.as_deref(), Some("Main track"));
    assert_eq!(diff.sections[1].tag, "CustomSection");
    assert_eq!(diff.sections[1].display_name, None);
    assert_eq!(diff.sections[2].tag, "Scenes");
    assert_eq!(diff.sections[2].status, DeepChangeStatus::Removed);
    assert_eq!(diff.sections[2].display_name.as_deref(), Some("Scenes"));
}
