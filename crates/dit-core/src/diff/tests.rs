use super::*;
use crate::meta::{SetStructure, StructureTrack, TrackKind};
use crate::store::{LeafEntry, ObjectId, ObjectKind};
use crate::tree::LeafKind;

fn leaf(text: &str) -> LeafEntry {
    LeafEntry {
        kind: LeafKind::Text,
        tag: None,
        object: ObjectId::of(ObjectKind::Blob, text.as_bytes()),
    }
}

fn part(kind: PartKind, tag: &str, id: Option<&str>, content: &str) -> PartEntry {
    PartEntry {
        kind,
        tag: Some(tag.to_owned()),
        id: id.map(str::to_owned),
        leaves: vec![leaf(content)],
    }
}

fn track(id: &str, content: &str) -> PartEntry {
    part(PartKind::Track, "AudioTrack", Some(id), content)
}

fn section(tag: &str, content: &str) -> PartEntry {
    part(PartKind::Section, tag, None, content)
}

fn gap(content: &str) -> PartEntry {
    PartEntry {
        kind: PartKind::Gap,
        tag: None,
        id: None,
        leaves: vec![leaf(content)],
    }
}

fn tree(parts: Vec<PartEntry>) -> TreeObject {
    TreeObject { parts }
}

fn named(id: i64, name: &str) -> StructureTrack {
    StructureTrack {
        kind: TrackKind::Audio,
        name: name.to_owned(),
        devices: vec![],
        id: Some(id),
        group_id: None,
        color: None,
    }
}

fn meta_with_tracks(tracks: Vec<StructureTrack>) -> SetMeta {
    SetMeta {
        structure: Some(SetStructure {
            tracks,
            clips: None,
            scenes: None,
            plugins: None,
            truncated: None,
        }),
        ..SetMeta::default()
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn identical_trees_and_metas_give_an_empty_diff() {
    let t = tree(vec![gap("g"), track("1", "kick"), section("Locators", "l")]);
    let meta = SetMeta {
        tempo: Some("120".into()),
        ..SetMeta::default()
    };
    let diff = diff_trees(&t, Some(&meta), &t.clone(), Some(&meta.clone()));
    assert_eq!(diff, DiffSummary::default());
    assert_eq!(summary_line(&diff, Some(&meta), Some(&meta)), "no changes");
}

#[test]
fn a_track_only_in_b_is_added_and_one_only_in_a_is_removed() {
    let a = tree(vec![track("1", "kick"), track("2", "snare")]);
    let b = tree(vec![track("1", "kick"), track("3", "hat")]);
    let diff = diff_trees(&a, None, &b, None);
    assert_eq!(diff.tracks_added, strings(&["AudioTrack 3"]));
    assert_eq!(diff.tracks_removed, strings(&["AudioTrack 2"]));
    assert!(diff.tracks_changed.is_empty());
}

#[test]
fn a_track_with_a_different_digest_is_changed() {
    let a = tree(vec![track("1", "kick"), track("2", "snare")]);
    let b = tree(vec![track("1", "kick"), track("2", "snare v2")]);
    let diff = diff_trees(&a, None, &b, None);
    assert_eq!(diff.tracks_changed, strings(&["AudioTrack 2"]));
    assert!(diff.tracks_added.is_empty() && diff.tracks_removed.is_empty());
}

#[test]
fn a_track_whose_id_changed_with_identical_content_is_removed_and_added() {
    let a = tree(vec![track("1", "same")]);
    let b = tree(vec![track("9", "same")]);
    let diff = diff_trees(&a, None, &b, None);
    assert_eq!(diff.tracks_removed, strings(&["AudioTrack 1"]));
    assert_eq!(diff.tracks_added, strings(&["AudioTrack 9"]));
    assert!(diff.tracks_changed.is_empty());
}

#[test]
fn tracks_without_an_id_pair_by_position_among_their_tag() {
    let idless = |content| part(PartKind::Track, "MidiTrack", None, content);
    let a = tree(vec![idless("one"), track("5", "x"), idless("two")]);
    let b = tree(vec![idless("one"), idless("two changed"), track("5", "x")]);
    let diff = diff_trees(&a, None, &b, None);
    assert_eq!(diff.tracks_changed, strings(&["MidiTrack"]));
    assert!(diff.tracks_added.is_empty() && diff.tracks_removed.is_empty());
}

#[test]
fn repeated_ids_pair_by_occurrence() {
    let a = tree(vec![track("1", "a"), track("1", "b")]);
    let b = tree(vec![track("1", "a")]);
    let diff = diff_trees(&a, None, &b, None);
    assert_eq!(diff.tracks_removed, strings(&["AudioTrack 1"]));
}

#[test]
fn tracks_are_named_from_the_structure_of_the_side_they_come_from() {
    let a_meta = meta_with_tracks(vec![named(2, "Old Snare"), named(1, "Kick")]);
    let b_meta = meta_with_tracks(vec![named(1, "Kick Renamed"), named(3, "Hat")]);
    let a = tree(vec![track("1", "kick"), track("2", "snare")]);
    let b = tree(vec![track("1", "kick v2"), track("3", "hat")]);
    let diff = diff_trees(&a, Some(&a_meta), &b, Some(&b_meta));
    assert_eq!(diff.tracks_added, strings(&["Hat"]));
    assert_eq!(diff.tracks_removed, strings(&["Old Snare"]));
    assert_eq!(diff.tracks_changed, strings(&["Kick Renamed"]));
}

#[test]
fn a_track_falls_back_to_tag_and_id_without_a_match_and_to_the_tag_without_an_id() {
    let meta = meta_with_tracks(vec![named(7, "Seven")]);
    let non_numeric = track("abc", "x");
    assert_eq!(track_name(&non_numeric, Some(&meta)), "AudioTrack abc");
    assert_eq!(track_name(&track("8", "x"), Some(&meta)), "AudioTrack 8");
    assert_eq!(
        track_name(&track("7", "x"), Some(&SetMeta::default())),
        "AudioTrack 7"
    );
    let no_id = part(PartKind::Track, "MidiTrack", None, "x");
    assert_eq!(track_name(&no_id, Some(&meta)), "MidiTrack");
}

#[test]
fn a_changed_added_or_removed_section_is_listed_by_tag_and_gaps_are_ignored() {
    let a = tree(vec![
        gap("before"),
        section("Locators", "l"),
        section("Scenes", "s"),
        section("Gone", "g"),
    ]);
    let b = tree(vec![
        gap("different gap"),
        section("Locators", "l"),
        section("Scenes", "s2"),
        section("New", "n"),
    ]);
    let diff = diff_trees(&a, None, &b, None);
    assert_eq!(diff.sections_changed, strings(&["Scenes", "New", "Gone"]));
    assert!(diff.tracks_changed.is_empty());
}

#[test]
fn scalars_report_the_fields_that_differ_in_order() {
    let a = SetMeta {
        tempo: Some("120".into()),
        time_signature: Some("4/4".into()),
        root_note: Some("C".into()),
        scale: Some("Minor".into()),
        scenes_count: Some(8),
        daw_version: Some("12.0".into()),
        ..SetMeta::default()
    };
    let b = SetMeta {
        tempo: Some("124".into()),
        time_signature: Some("3/4".into()),
        root_note: Some("C".into()),
        scale: Some("Major".into()),
        scenes_count: Some(9),
        daw_version: None,
        ..SetMeta::default()
    };
    let t = tree(vec![]);
    let diff = diff_trees(&t, Some(&a), &t, Some(&b));
    let change = |field: &str, from: Option<&str>, to: Option<&str>| ScalarChange {
        field: field.to_owned(),
        from: from.map(str::to_owned),
        to: to.map(str::to_owned),
    };
    assert_eq!(
        diff.scalars,
        vec![
            change("tempo", Some("120"), Some("124")),
            change("time signature", Some("4/4"), Some("3/4")),
            change("key", Some("C Minor"), Some("C Major")),
            change("scenes", Some("8"), Some("9")),
            change("DAW", Some("12.0"), None),
        ]
    );
    assert_eq!(
        summary_line(&diff, Some(&a), Some(&b)),
        "tempo 120 → 124, time sig 4/4 → 3/4, key C Minor → C Major, +1 scene"
    );
}

#[test]
fn a_key_with_only_one_of_root_and_scale_reads_as_that_part() {
    let a = SetMeta::default();
    let b = SetMeta {
        root_note: Some("F".into()),
        ..SetMeta::default()
    };
    let t = tree(vec![]);
    let diff = diff_trees(&t, Some(&a), &t, Some(&b));
    assert_eq!(diff.scalars.len(), 1);
    assert_eq!(diff.scalars[0].to.as_deref(), Some("F"));
    assert_eq!(summary_line(&diff, Some(&a), Some(&b)), "key — → F");
}

#[test]
fn scalars_are_empty_unless_both_sides_have_meta() {
    let with = SetMeta {
        tempo: Some("120".into()),
        ..SetMeta::default()
    };
    let t = tree(vec![]);
    assert!(diff_trees(&t, Some(&with), &t, None).scalars.is_empty());
    assert!(diff_trees(&t, None, &t, Some(&with)).scalars.is_empty());
}

#[test]
fn the_summary_line_counts_tracks_and_uses_the_singular_for_one() {
    let one = DiffSummary {
        tracks_added: strings(&["A"]),
        tracks_removed: strings(&["B"]),
        ..DiffSummary::default()
    };
    assert_eq!(summary_line(&one, None, None), "+1 track, \u{2212}1 track");
    let many = DiffSummary {
        tracks_added: strings(&["A", "B"]),
        tracks_changed: strings(&["Bass"]),
        sections_changed: strings(&["Locators"]),
        scalars: vec![ScalarChange {
            field: "tempo".into(),
            from: Some("120".into()),
            to: Some("124".into()),
        }],
        ..DiffSummary::default()
    };
    assert_eq!(
        summary_line(&many, None, None),
        "+2 tracks, ~Locators, tempo 120 → 124"
    );
}

#[test]
fn five_items_are_named_in_full_and_more_fold_into_and_n_more() {
    let five = DiffSummary {
        sections_changed: strings(&["A", "B", "C", "D", "E"]),
        ..DiffSummary::default()
    };
    assert_eq!(summary_line(&five, None, None), "~A, ~B, ~C, ~D, ~E");
    let eight = DiffSummary {
        tracks_added: strings(&["N"]),
        sections_changed: strings(&["A", "B", "C", "D", "E", "F", "G"]),
        ..DiffSummary::default()
    };
    assert_eq!(
        summary_line(&eight, None, None),
        "+1 track, ~A, ~B, ~C, ~D, and 3 more"
    );
}

#[test]
fn a_summary_serialises_in_camel_case() {
    let value = serde_json::to_value(DiffSummary::default()).unwrap();
    for key in [
        "tracksAdded",
        "tracksRemoved",
        "tracksChanged",
        "sectionsChanged",
        "scalars",
        "samplesReplaced",
    ] {
        assert!(value.get(key).is_some(), "{key}");
    }
}

/// The suggested message's grammar, row by row against the web's save chips (`diffSaves` in
/// `packages/session-diff`, whose `index.test.ts` the expected words are copied from).
mod clauses {
    use super::*;
    use crate::meta::{ClipCounts, SetStructure, StructureTrack, TrackKind};
    use serde_json::json;

    fn track(id: i64, name: &str, devices: &[&str]) -> StructureTrack {
        StructureTrack {
            kind: TrackKind::Audio,
            name: name.to_owned(),
            devices: devices.iter().map(|d| (*d).to_owned()).collect(),
            id: Some(id),
            group_id: None,
            color: None,
        }
    }

    fn set(tracks: Vec<StructureTrack>) -> SetMeta {
        SetMeta {
            structure: Some(SetStructure {
                tracks,
                clips: Some(ClipCounts { audio: 0, midi: 0 }),
                scenes: None,
                plugins: None,
                truncated: None,
            }),
            ..SetMeta::default()
        }
    }

    fn words(diff: &DiffSummary, before: &SetMeta, after: &SetMeta) -> Vec<String> {
        summary_clauses(diff, Some(before), Some(after))
            .into_iter()
            .map(|clause| clause.text)
            .collect()
    }

    /// What `diff_trees` makes of two metas with no tree difference.
    fn scalar_words(before: &SetMeta, after: &SetMeta) -> Vec<String> {
        let empty = tree(vec![]);
        let diff = diff_trees(&empty, Some(before), &empty, Some(after));
        words(&diff, before, after)
    }

    #[test]
    fn tracks_added_and_removed_are_counted_with_the_singular_for_one() {
        let diff = DiffSummary {
            tracks_added: strings(&["Keys", "Perc"]),
            tracks_removed: strings(&["Bass"]),
            ..DiffSummary::default()
        };
        assert_eq!(
            words(&diff, &SetMeta::default(), &SetMeta::default()),
            ["+2 tracks", "\u{2212}1 track"]
        );
    }

    #[test]
    fn a_device_gained_or_lost_is_named_with_its_track() {
        let before = set(vec![
            track(1, "Bass", &["Saturator"]),
            track(2, "Vox", &["Reverb", "Compressor"]),
        ]);
        let after = set(vec![
            track(1, "Bass", &["Saturator", "EQ Eight"]),
            track(2, "Vox", &["Compressor"]),
        ]);
        let diff = DiffSummary {
            tracks_changed: strings(&["Bass", "Vox"]),
            ..DiffSummary::default()
        };
        assert_eq!(
            words(&diff, &before, &after),
            ["+EQ Eight on Bass", "\u{2212}Reverb on Vox"],
            "no ~Bass or ~Vox: the devices say what changed"
        );
    }

    #[test]
    fn device_changes_past_the_third_are_summed() {
        let before = set(vec![track(1, "A", &[]), track(2, "B", &[])]);
        let after = set(vec![
            track(1, "A", &["d1", "d2"]),
            track(2, "B", &["d3", "d4", "d5"]),
        ]);
        let diff = DiffSummary::default();
        assert_eq!(
            words(&diff, &before, &after),
            ["+d1 on A", "+d2 on A", "+d3 on B", "2 device changes"]
        );
        let one_more = set(vec![
            track(1, "A", &["d1", "d2"]),
            track(2, "B", &["d3", "d4"]),
        ]);
        assert_eq!(
            words(&diff, &before, &one_more),
            ["+d1 on A", "+d2 on A", "+d3 on B", "1 device change"]
        );
    }

    #[test]
    fn a_renamed_track_is_old_to_new_and_not_also_an_edit() {
        let before = set(vec![track(1, "Old", &["EQ Eight"]), track(2, "Keep", &[])]);
        let after = set(vec![track(1, "New", &["EQ Eight"]), track(2, "Keep", &[])]);
        let diff = DiffSummary {
            tracks_changed: strings(&["New"]),
            ..DiffSummary::default()
        };
        assert_eq!(words(&diff, &before, &after), ["Old \u{2192} New"]);
    }

    #[test]
    fn a_track_renamed_and_given_a_device_at_once_is_still_one_track() {
        let before = set(vec![track(1, "Old", &[])]);
        let after = set(vec![track(1, "New", &["Reverb"])]);
        let diff = DiffSummary {
            tracks_changed: strings(&["New"]),
            ..DiffSummary::default()
        };
        assert_eq!(
            words(&diff, &before, &after),
            ["Old \u{2192} New", "+Reverb on New"]
        );
    }

    #[test]
    fn track_edits_without_structural_changes_are_omitted_from_clauses_and_counted_in_summary_line()
    {
        let both = set(vec![track(1, "Bass", &["Saturator"])]);
        let diff = DiffSummary {
            tracks_changed: strings(&["Bass"]),
            sections_changed: strings(&["Locators"]),
            ..DiffSummary::default()
        };
        assert_eq!(words(&diff, &both, &both), ["~Locators"]);
        assert_eq!(
            summary_clauses(&diff, None, None)
                .iter()
                .map(|c| c.kind)
                .collect::<Vec<_>>(),
            [ClauseKind::Section],
        );

        let one_track = DiffSummary {
            tracks_changed: strings(&["1-Audio"]),
            ..DiffSummary::default()
        };
        assert!(summary_clauses(&one_track, None, None).is_empty());
        assert_eq!(summary_line(&one_track, None, None), "Edited 1 track");

        let many_tracks = DiffSummary {
            tracks_changed: strings(&[
                "1-Audio",
                "9-Pigments",
                "14-Kontakt 8",
                "15-Serum 2",
                "21-Piano V3",
                "22-Pad",
            ]),
            ..DiffSummary::default()
        };
        assert!(summary_clauses(&many_tracks, None, None).is_empty());
        assert_eq!(summary_line(&many_tracks, None, None), "Edited 6 tracks");
    }

    #[test]
    fn the_musical_fields_are_transitions() {
        let meta = |tempo: &str, signature: &str, scale: &str| SetMeta {
            tempo: Some(tempo.into()),
            time_signature: Some(signature.into()),
            root_note: Some("A".into()),
            scale: Some(scale.into()),
            ..SetMeta::default()
        };
        assert_eq!(
            scalar_words(&meta("126", "4/4", "Minor"), &meta("128", "3/4", "Major")),
            [
                "tempo 126 \u{2192} 128",
                "time sig 4/4 \u{2192} 3/4",
                "key A Minor \u{2192} A Major"
            ]
        );
        let root_only = SetMeta {
            root_note: Some("C".into()),
            ..meta("126", "4/4", "Minor")
        };
        assert_eq!(
            scalar_words(&meta("126", "4/4", "Minor"), &root_only),
            ["key A Minor \u{2192} C Minor"],
            "the root note and scale are one key"
        );
    }

    #[test]
    fn a_tempo_is_a_number_not_a_string() {
        let tempo = |text: &str| SetMeta {
            tempo: Some(text.into()),
            ..SetMeta::default()
        };
        assert!(scalar_words(&tempo("126"), &tempo("126.0")).is_empty());
        assert_eq!(
            scalar_words(&tempo("120.0"), &tempo("124.50")),
            ["tempo 120 \u{2192} 124.5"]
        );
    }

    #[test]
    fn a_value_with_no_before_reads_as_a_dash_and_one_that_went_away_is_not_worded() {
        let blank = SetMeta::default();
        let keyed = SetMeta {
            root_note: Some("F".into()),
            tempo: Some("120".into()),
            ..SetMeta::default()
        };
        assert_eq!(
            scalar_words(&blank, &keyed),
            ["tempo \u{2014} \u{2192} 120", "key \u{2014} \u{2192} F"]
        );
        assert!(scalar_words(&keyed, &blank).is_empty());
    }

    #[test]
    fn scenes_are_a_signed_count_and_the_daw_version_a_bare_transition() {
        let meta = |scenes: i64, daw: &str| SetMeta {
            scenes_count: Some(scenes),
            daw_version: Some(daw.into()),
            ..SetMeta::default()
        };
        assert_eq!(
            scalar_words(
                &meta(8, "Ableton Live 12.3"),
                &meta(10, "Ableton Live 12.4")
            ),
            ["+2 scenes", "Ableton Live 12.3 \u{2192} Ableton Live 12.4"]
        );
        assert_eq!(
            scalar_words(&meta(8, "x"), &meta(7, "x")),
            ["\u{2212}1 scene"]
        );
    }

    #[test]
    fn clips_and_sample_files_are_signed_counts() {
        let mut before = set(vec![]);
        let mut after = set(vec![]);
        before.structure.as_mut().unwrap().clips = Some(ClipCounts { audio: 4, midi: 3 });
        after.structure.as_mut().unwrap().clips = Some(ClipCounts { audio: 7, midi: 2 });
        before.sample_paths = Some(strings(&["a.wav", "b.wav"]));
        after.sample_paths = Some(strings(&["b.wav", "c.wav", "d.wav"]));
        assert_eq!(
            words(&DiffSummary::default(), &before, &after),
            [
                "+3 audio clips",
                "\u{2212}1 midi clip",
                "+2 samples",
                "\u{2212}1 sample"
            ]
        );
    }

    #[test]
    fn the_spec_example_reads_in_order() {
        let before = set(vec![track(1, "Bass", &[])]);
        let mut after = set(vec![track(1, "Bass", &["EQ Eight"])]);
        after.tempo = Some("124".into());
        let mut before = before;
        before.tempo = Some("120".into());
        let diff = DiffSummary {
            tracks_added: strings(&["Keys", "Perc"]),
            tracks_changed: strings(&["Bass"]),
            scalars: scalars(&before, &after),
            ..DiffSummary::default()
        };
        assert_eq!(
            summary_line(&diff, Some(&before), Some(&after)),
            "+2 tracks, +EQ Eight on Bass, tempo 120 \u{2192} 124"
        );
    }

    #[test]
    fn a_replaced_sample_is_named_by_its_file() {
        let diff = DiffSummary {
            samples_replaced: strings(&["kick.wav", "snare.wav"]),
            ..DiffSummary::default()
        };
        assert_eq!(
            summary_line(&diff, None, None),
            "Replaced sample kick.wav, Replaced sample snare.wav"
        );
    }

    #[test]
    fn clauses_past_five_fold_into_and_n_more_and_the_kinds_say_what_each_is() {
        let diff = DiffSummary {
            tracks_added: strings(&["N"]),
            sections_changed: strings(&["A", "B", "C", "D", "E", "F"]),
            ..DiffSummary::default()
        };
        let clauses = summary_clauses(&diff, None, None);
        assert_eq!(clauses.len(), 6);
        assert_eq!(
            clauses[5],
            Clause {
                kind: ClauseKind::More,
                text: "and 2 more".into()
            }
        );
        assert_eq!(clauses[0].kind, ClauseKind::Tracks);
        assert_eq!(
            summary_line(&diff, None, None),
            clauses
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            "the line is the clauses joined"
        );
    }

    #[test]
    fn no_clauses_is_no_changes_and_a_clause_serialises_in_camel_case() {
        assert_eq!(
            summary_line(&DiffSummary::default(), None, None),
            "no changes"
        );
        assert_eq!(
            serde_json::to_value(Clause {
                kind: ClauseKind::TimeSignature,
                text: "time sig 4/4 \u{2192} 3/4".into()
            })
            .unwrap(),
            json!({ "kind": "timeSignature", "text": "time sig 4/4 \u{2192} 3/4" })
        );
    }
}

#[cfg(feature = "store")]
mod repo {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::super::{DiffSummary, summary_line};
    use crate::daw::{Backup, Daw, DawError};
    use crate::meta::SetMeta;
    use crate::repo::Repo;
    use crate::tree::{Leaf, LeafKind, Part, PartKind, Tree};

    const MARKER: &[u8] = b"TEST\n";

    /// A DAW whose document is one Track part per line, tagged `Track` and
    /// identified by line number. Masking moves whatever follows `stamp=`
    /// to the side list.
    struct FakeDaw;

    static DAW: FakeDaw = FakeDaw;

    impl Daw for FakeDaw {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn display_name(&self) -> &'static str {
            "Fake"
        }
        fn set_extensions(&self) -> &'static [&'static str] {
            &["fset"]
        }
        fn managed_subfolders(&self) -> &'static [&'static str] {
            &[]
        }
        fn is_project_folder(&self, dir: &Path) -> bool {
            dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(" Project"))
        }
        fn find_sets(&self, _: &Path) -> std::io::Result<Vec<PathBuf>> {
            Ok(vec![])
        }
        fn decode(&self, file: &[u8]) -> Result<Vec<u8>, DawError> {
            file.strip_prefix(MARKER)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| DawError::Corrupt("missing marker".into()))
        }
        fn encode(&self, doc: &[u8]) -> Result<Vec<u8>, DawError> {
            Ok([MARKER, doc].concat())
        }
        fn split(&self, doc: &[u8]) -> Result<Tree, DawError> {
            let text =
                std::str::from_utf8(doc).map_err(|_| DawError::Malformed("not utf-8".into()))?;
            let parts = text
                .lines()
                .enumerate()
                .map(|(at, line)| Part {
                    kind: PartKind::Track,
                    tag: Some("Track".into()),
                    id: Some(at.to_string()),
                    leaves: vec![Leaf {
                        kind: LeafKind::Text,
                        tag: None,
                        bytes: line.as_bytes().to_vec(),
                    }],
                })
                .collect();
            Ok(Tree { parts })
        }
        fn mask(&self, text: &[u8], side: &mut Vec<String>) -> Vec<u8> {
            let text = std::str::from_utf8(text).unwrap();
            match text.split_once("stamp=") {
                Some((head, value)) => {
                    side.push(value.to_owned());
                    format!("{head}stamp=@").into_bytes()
                }
                None => text.as_bytes().to_vec(),
            }
        }
        fn unmask(&self, doc: &[u8], _: &[String]) -> Result<(Vec<u8>, usize), DawError> {
            Ok((doc.to_vec(), 0))
        }
        fn parse(&self, doc: &[u8]) -> Result<SetMeta, DawError> {
            let tempo = std::str::from_utf8(doc)
                .ok()
                .and_then(|text| text.lines().next())
                .map(str::to_owned);
            Ok(SetMeta {
                tempo,
                ..SetMeta::default()
            })
        }
        fn list_backups(&self, _: &Path) -> std::io::Result<Vec<Backup>> {
            Ok(vec![])
        }
    }

    fn record(repo: &Repo, doc: &str) -> crate::repo::Save {
        let path = repo.root().join("Song.fset");
        fs::write(&path, [MARKER, doc.as_bytes()].concat()).unwrap();
        let id = repo.record_save(&path).unwrap().unwrap();
        repo.read_save(&id).unwrap()
    }

    fn repo() -> (tempfile::TempDir, Repo) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Song Project");
        fs::create_dir_all(&dir).unwrap();
        let repo = Repo::init(&dir, &DAW).unwrap();
        (root, repo)
    }

    #[test]
    fn two_recorded_saves_differ_in_the_track_that_changed_and_in_meta() {
        let (_root, repo) = repo();
        let a = record(&repo, "120\nkick\nsnare");
        let b = record(&repo, "124\nkick\nsnare v2\nhat");
        let diff = repo.diff(&a, &b).unwrap();
        assert_eq!(diff.tracks_added, vec!["Track 3".to_owned()]);
        assert_eq!(
            diff.tracks_changed,
            vec!["Track 0".to_owned(), "Track 2".to_owned()]
        );
        assert_eq!(diff.scalars.len(), 1);
        assert_eq!(diff.scalars[0].field, "tempo");
    }

    #[test]
    fn a_view_only_pair_of_recorded_saves_has_an_empty_diff() {
        let (_root, repo) = repo();
        let a = record(&repo, "120\nkick stamp=111");
        let b = record(&repo, "120\nkick stamp=222");
        assert!(b.view_only);
        let diff = repo.diff(&a, &b).unwrap();
        assert_eq!(diff, DiffSummary::default());
        assert_eq!(
            summary_line(&diff, a.meta.as_ref(), b.meta.as_ref()),
            "no changes"
        );
    }

    #[test]
    fn a_save_whose_tree_is_missing_is_a_store_error() {
        let (_root, repo) = repo();
        let a = record(&repo, "120\nkick");
        let mut b = a.clone();
        b.tree = Some(crate::store::ObjectId::of(
            crate::store::ObjectKind::Tree,
            b"absent",
        ));
        assert!(matches!(
            repo.diff(&a, &b),
            Err(crate::repo::RepoError::Store(_))
        ));
    }

    #[test]
    fn a_save_whose_tree_id_names_another_kind_of_object_is_malformed() {
        let (_root, repo) = repo();
        let a = record(&repo, "120\nkick");
        let mut b = a.clone();
        b.tree = a.side;
        assert!(matches!(
            repo.diff(&a, &b),
            Err(crate::repo::RepoError::Store(
                crate::store::StoreError::Malformed(_)
            ))
        ));
    }

    #[test]
    fn repo_deep_diff_pairs_recorded_saves_and_refuses_unreadable_saves() {
        let (_root, repo) = repo();
        let a = record(&repo, "120\nkick\nsnare");
        let b = record(&repo, "124\nkick\nsnare v2\nhat");
        let deep = repo.deep_diff(&a, &b).unwrap();
        assert!(!deep.truncated);
        assert_eq!(deep.tracks.len(), 3);
        assert_eq!(deep.tracks[0].name, "Track 0");
        assert_eq!(
            deep.tracks[0].status,
            crate::deep_diff::DeepChangeStatus::Changed
        );
        assert_eq!(deep.tracks[1].name, "Track 2");
        assert_eq!(
            deep.tracks[1].status,
            crate::deep_diff::DeepChangeStatus::Changed
        );
        assert_eq!(deep.tracks[2].name, "Track 3");
        assert_eq!(
            deep.tracks[2].status,
            crate::deep_diff::DeepChangeStatus::Added
        );

        let mut unreadable = b.clone();
        unreadable.tree = None;
        assert!(matches!(
            repo.deep_diff(&a, &unreadable),
            Err(crate::repo::RepoError::NoDocument)
        ));
    }
}

#[test]
fn a_branchs_first_commit_is_suggested_as_one_initial_clause() {
    let clauses = initial_clauses();
    assert_eq!(
        clauses,
        [Clause {
            kind: ClauseKind::Initial,
            text: "Initial commit".to_string()
        }]
    );
    assert_eq!(clauses[0].text, INITIAL_COMMIT);
}

#[test]
fn device_diffing_is_multiset_aware_and_disambiguates_duplicate_track_names() {
    let with_devices = |id: Option<i64>, name: &str, devices: &[&str]| StructureTrack {
        kind: TrackKind::Audio,
        name: name.to_owned(),
        devices: devices.iter().map(|d| (*d).to_owned()).collect(),
        id,
        group_id: None,
        color: None,
    };
    let a_meta = meta_with_tracks(vec![
        with_devices(Some(1), "Audio", &["EQ Eight"]),
        with_devices(Some(2), "Audio", &["Reverb", "Reverb"]),
    ]);
    let b_meta = meta_with_tracks(vec![
        with_devices(Some(1), "Audio", &["EQ Eight", "EQ Eight"]),
        with_devices(Some(2), "Audio", &["Reverb"]),
    ]);
    let a = tree(vec![track("1", "a1"), track("2", "a2")]);
    let b = tree(vec![track("1", "b1"), track("2", "b2")]);
    let diff = diff_trees(&a, Some(&a_meta), &b, Some(&b_meta));
    let line = summary_line(&diff, Some(&a_meta), Some(&b_meta));
    assert_eq!(line, "+EQ Eight on Audio, \u{2212}Reverb on Audio");

    // When one duplicate-named track gains a device and the other only edits XML,
    // the device change is reported without a `~Audio` track-name clause.
    let b_meta_one_dev = meta_with_tracks(vec![
        with_devices(Some(1), "Audio", &["EQ Eight", "EQ Eight"]),
        with_devices(Some(2), "Audio", &["Reverb", "Reverb"]),
    ]);
    let diff_one_dev = diff_trees(&a, Some(&a_meta), &b, Some(&b_meta_one_dev));
    let line_one_dev = summary_line(&diff_one_dev, Some(&a_meta), Some(&b_meta_one_dev));
    assert_eq!(line_one_dev, "+EQ Eight on Audio");
}

#[test]
fn deleting_a_track_does_not_report_shifted_auto_numbered_tracks_as_renames() {
    let mk = |kind: TrackKind, id: i64, name: &str| StructureTrack {
        kind,
        name: name.to_owned(),
        devices: vec![],
        id: Some(id),
        group_id: None,
        color: None,
    };
    let a_meta = meta_with_tracks(vec![
        mk(TrackKind::Audio, 1, "1-Deleted"),
        mk(TrackKind::Audio, 2, "2 Audio"),
        mk(TrackKind::Group, 3, "3-Group"),
        mk(TrackKind::Midi, 4, "4-Serum 2"),
        mk(TrackKind::Audio, 5, "05 Kick"),
        mk(TrackKind::Audio, 6, "6-119-Audio 0001"),
        mk(TrackKind::Audio, 7, "Bass #1"),
        mk(TrackKind::Return, 8, "A Reverb"),
        mk(TrackKind::Return, 9, "B Delay"),
    ]);
    let b_meta = meta_with_tracks(vec![
        mk(TrackKind::Audio, 2, "1 Audio"),
        mk(TrackKind::Group, 3, "2-Group"),
        mk(TrackKind::Midi, 4, "3-Serum 2"),
        mk(TrackKind::Audio, 5, "04 Kick"),
        mk(TrackKind::Audio, 6, "5-119-Audio 0001"),
        mk(TrackKind::Audio, 7, "Bass #1"),
        mk(TrackKind::Return, 9, "A Delay"),
    ]);
    let a = tree(vec![
        track("1", "deleted"),
        track("2", "t2"),
        track("3", "t3"),
        track("4", "t4"),
        track("5", "t5"),
        track("6", "t6"),
        track("7", "t7"),
        track("8", "r1"),
        track("9", "r2"),
    ]);
    let b = tree(vec![
        track("2", "t2"),
        track("3", "t3"),
        track("4", "t4"),
        track("5", "t5"),
        track("6", "t6"),
        track("7", "t7"),
        track("9", "r2"),
    ]);
    let diff = diff_trees(&a, Some(&a_meta), &b, Some(&b_meta));
    assert_eq!(
        summary_line(&diff, Some(&a_meta), Some(&b_meta)),
        "\u{2212}2 tracks"
    );
}

#[test]
fn real_renames_on_auto_numbered_tracks_are_still_reported() {
    let a_meta = meta_with_tracks(vec![
        named(1, "1-Deleted"),
        named(2, "2 Audio"),
        named(3, "3-Serum 2"),
        named(4, "4-Pad"),
    ]);
    let b_meta = meta_with_tracks(vec![
        named(2, "1 Vox"),
        named(3, "Serum 2"),
        named(4, "3-Pad"),
    ]);
    let a = tree(vec![
        track("1", "d"),
        track("2", "t2a"),
        track("3", "t3a"),
        track("4", "t4"),
    ]);
    let b = tree(vec![track("2", "t2b"), track("3", "t3b"), track("4", "t4")]);
    let diff = diff_trees(&a, Some(&a_meta), &b, Some(&b_meta));
    assert_eq!(
        summary_line(&diff, Some(&a_meta), Some(&b_meta)),
        "\u{2212}1 track, 2 Audio \u{2192} 1 Vox, 3-Serum 2 \u{2192} Serum 2"
    );
}

#[test]
fn prompt_text_omits_blob_only_tracks_when_concrete_changes_exist() {
    let diff = DetailedDiff {
        tracks_changed: vec![
            TrackChange {
                name: "Kick".to_string(),
                renamed_from: None,
                kind: Some(TrackKind::Audio),
                group: Some("DRUMS".to_string()),
                existing_devices: vec!["Compressor".to_string()],
                devices_added: vec![],
                devices_removed: vec![],
                details: vec!["volume -2.0 dB -> 0.0 dB".to_string()],
                blob_only_plugins: vec!["PhaseMistress".to_string()],
            },
            TrackChange {
                name: "9-Phase Plant".to_string(),
                renamed_from: None,
                kind: Some(TrackKind::Midi),
                group: Some("SYNTHS".to_string()),
                existing_devices: vec!["Phase Plant".to_string()],
                devices_added: vec![],
                devices_removed: vec![],
                details: vec![],
                blob_only_plugins: vec!["Phase Plant".to_string()],
            },
            TrackChange {
                name: "10-Serum 2".to_string(),
                renamed_from: None,
                kind: Some(TrackKind::Midi),
                group: Some("SYNTHS".to_string()),
                existing_devices: vec!["Serum 2".to_string()],
                devices_added: vec![],
                devices_removed: vec![],
                details: vec![],
                blob_only_plugins: vec!["Serum 2".to_string()],
            },
        ],
        ..DetailedDiff::default()
    };

    let prompt = diff.to_prompt_text(Some("Song"));
    assert!(prompt.contains("Tracks changed:"), "{prompt}");
    assert!(prompt.contains("Kick"), "{prompt}");
    assert!(prompt.contains("volume -2.0 dB -> 0.0 dB"), "{prompt}");
    assert!(!prompt.contains("Phase Plant"), "{prompt}");
    assert!(!prompt.contains("Serum 2"), "{prompt}");
    assert!(!prompt.contains("PhaseMistress"), "{prompt}");
    assert!(!prompt.contains("Plugin state blobs changed"), "{prompt}");
}

#[test]
fn prompt_text_uses_distinct_blob_only_section_when_only_plugin_blobs_changed() {
    let diff = DetailedDiff {
        tracks_changed: vec![TrackChange {
            name: "9-Phase Plant".to_string(),
            renamed_from: None,
            kind: Some(TrackKind::Midi),
            group: Some("SYNTHS".to_string()),
            existing_devices: vec!["Phase Plant".to_string()],
            devices_added: vec![],
            devices_removed: vec![],
            details: vec![],
            blob_only_plugins: vec!["Phase Plant".to_string()],
        }],
        ..DetailedDiff::default()
    };

    let prompt = diff.to_prompt_text(Some("Song"));
    assert!(
        prompt.contains("Plugin state blobs changed (no mixer, clip, automation, or named parameter changes; may include untouched plugins with runtime state):"),
        "{prompt}"
    );
    assert!(
        prompt.contains("- [midi] 9-Phase Plant (in group: SYNTHS): Phase Plant"),
        "{prompt}"
    );
    assert!(!prompt.contains("Tracks changed:"), "{prompt}");
    assert!(!prompt.contains("tweaked Phase Plant"), "{prompt}");
}
