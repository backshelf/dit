//! Tests for DAG LCA, 3-way merge, conflict state persistence, multi-commit
//! rebase, Live-open guards, and cycle safety.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::commit::{Commit, CommitKind};
use super::merge::{MERGE_STATE_FILE, MergeResult};
use super::rebase::{REBASE_STATE_FILE, RebaseResult};
use super::{Repo, RepoError};
use crate::daw::{Backup, Daw, DawError};
use crate::merge::{MergeOutcome, MergeReport, TrackConflict, TrackPick, TrackSideSummary};
use crate::meta::SetMeta;
use crate::store::{ObjectId, ObjectKind, ObjectRead};
use crate::tree::{Leaf, LeafKind, Part, PartKind, Tree};

const MOCK_MARKER: &[u8] = b"MOCK\n";

/// A deterministic track-keyed mock DAW that supports real 3-way track merging
/// over documents formatted as `track:<key>=<value>\n`.
struct MockMergeDaw;

static MOCK_MERGE_DAW: MockMergeDaw = MockMergeDaw;

fn parse_tracks(doc: &[u8]) -> Result<BTreeMap<String, String>, DawError> {
    let text = std::str::from_utf8(doc).map_err(|_| DawError::Malformed("not utf-8".into()))?;
    let mut tracks = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let rest = line
            .strip_prefix("track:")
            .ok_or_else(|| DawError::Malformed(format!("bad line: {line}")))?;
        let (key, value) = rest
            .split_once('=')
            .ok_or_else(|| DawError::Malformed(format!("missing '=' in: {line}")))?;
        tracks.insert(key.to_string(), value.to_string());
    }
    Ok(tracks)
}

fn format_tracks(tracks: &BTreeMap<String, String>) -> Vec<u8> {
    let mut out = String::new();
    for (key, value) in tracks {
        out.push_str(&format!("track:{key}={value}\n"));
    }
    out.into_bytes()
}

fn side_summary(key: &str, value: Option<&String>) -> TrackSideSummary {
    match value {
        Some(v) => TrackSideSummary {
            name: key.to_string(),
            kind: "audio".to_string(),
            devices: vec![v.clone()],
            color: None,
            deleted: false,
        },
        None => TrackSideSummary {
            name: key.to_string(),
            kind: "audio".to_string(),
            devices: Vec::new(),
            color: None,
            deleted: true,
        },
    }
}

impl Daw for MockMergeDaw {
    fn id(&self) -> &'static str {
        "mock-merge"
    }
    fn display_name(&self) -> &'static str {
        "MockMerge"
    }
    fn set_extensions(&self) -> &'static [&'static str] {
        &["mset"]
    }
    fn managed_subfolders(&self) -> &'static [&'static str] {
        &[]
    }
    fn is_project_folder(&self, dir: &Path) -> bool {
        dir.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(" Project"))
    }
    fn find_sets(&self, project: &Path) -> std::io::Result<Vec<PathBuf>> {
        let mut sets = Vec::new();
        for entry in fs::read_dir(project)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("mset") && path.is_file() {
                sets.push(path);
            }
        }
        sets.sort();
        Ok(sets)
    }
    fn decode(&self, file: &[u8]) -> Result<Vec<u8>, DawError> {
        file.strip_prefix(MOCK_MARKER)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| DawError::Corrupt("missing MOCK marker".into()))
    }
    fn encode(&self, doc: &[u8]) -> Result<Vec<u8>, DawError> {
        Ok([MOCK_MARKER, doc].concat())
    }
    fn split(&self, doc: &[u8]) -> Result<Tree, DawError> {
        let text = std::str::from_utf8(doc).map_err(|_| DawError::Malformed("not utf-8".into()))?;
        let parts = text
            .lines()
            .filter(|l| !l.is_empty())
            .enumerate()
            .map(|(idx, line)| Part {
                kind: PartKind::Track,
                tag: Some("Track".into()),
                id: Some(idx.to_string()),
                leaves: vec![Leaf {
                    kind: LeafKind::Text,
                    tag: None,
                    bytes: format!("{line}\n").into_bytes(),
                }],
            })
            .collect();
        Ok(Tree { parts })
    }
    fn mask(&self, text: &[u8], _side: &mut Vec<String>) -> Vec<u8> {
        text.to_vec()
    }
    fn unmask(&self, text: &[u8], _side: &[String]) -> Result<(Vec<u8>, usize), DawError> {
        Ok((text.to_vec(), 0))
    }
    fn parse(&self, _doc: &[u8]) -> Result<SetMeta, DawError> {
        Ok(SetMeta::default())
    }
    fn list_backups(&self, _set: &Path) -> std::io::Result<Vec<Backup>> {
        Ok(Vec::new())
    }
    fn merge_documents(
        &self,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
        picks: &BTreeMap<String, TrackPick>,
    ) -> Result<MergeOutcome, DawError> {
        let base_map = parse_tracks(base)?;
        let ours_map = parse_tracks(ours)?;
        let theirs_map = parse_tracks(theirs)?;

        let mut all_keys = BTreeMap::new();
        for k in base_map
            .keys()
            .chain(ours_map.keys())
            .chain(theirs_map.keys())
        {
            all_keys.insert(k.clone(), ());
        }

        let mut merged = BTreeMap::new();
        let mut report = MergeReport {
            tracks_added_from_theirs: Vec::new(),
            tracks_taken_from_theirs: Vec::new(),
            tracks_removed_from_theirs: Vec::new(),
            tracks_kept_from_ours: Vec::new(),
            conflicts: Vec::new(),
        };

        for key in all_keys.keys() {
            let b = base_map.get(key);
            let o = ours_map.get(key);
            let t = theirs_map.get(key);

            if o == t {
                if let Some(val) = o {
                    merged.insert(key.clone(), val.clone());
                }
            } else if o == b {
                match t {
                    Some(val) => {
                        merged.insert(key.clone(), val.clone());
                        if b.is_none() {
                            report.tracks_added_from_theirs.push(key.clone());
                        } else {
                            report.tracks_taken_from_theirs.push(key.clone());
                        }
                    }
                    None => {
                        report.tracks_removed_from_theirs.push(key.clone());
                    }
                }
            } else if t == b {
                if let Some(val) = o {
                    merged.insert(key.clone(), val.clone());
                    report.tracks_kept_from_ours.push(key.clone());
                }
            } else {
                match picks.get(key) {
                    Some(TrackPick::Ours) => {
                        if let Some(val) = o {
                            merged.insert(key.clone(), val.clone());
                        }
                        report.tracks_kept_from_ours.push(key.clone());
                    }
                    Some(TrackPick::Theirs) => {
                        if let Some(val) = t {
                            merged.insert(key.clone(), val.clone());
                            report.tracks_taken_from_theirs.push(key.clone());
                        } else {
                            report.tracks_removed_from_theirs.push(key.clone());
                        }
                    }
                    None => {
                        report.conflicts.push(TrackConflict {
                            key: key.clone(),
                            track_id: None,
                            name: key.clone(),
                            kind: "audio".to_string(),
                            ours: side_summary(key, o),
                            theirs: side_summary(key, t),
                            ours_diff: None,
                            theirs_diff: None,
                        });
                    }
                }
            }
        }

        if report.conflicts.is_empty() {
            Ok(MergeOutcome::Clean {
                document: format_tracks(&merged),
                report,
            })
        } else {
            let conflicts = report.conflicts.clone();
            Ok(MergeOutcome::Conflicts { conflicts, report })
        }
    }
}

fn mock_repo() -> (tempfile::TempDir, Repo) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("Merge Project");
    fs::create_dir_all(&project).unwrap();
    let repo = Repo::init(&project, &MOCK_MERGE_DAW).unwrap();
    (dir, repo)
}

fn doc(pairs: &[(&str, &str)]) -> String {
    let mut map = BTreeMap::new();
    for &(k, v) in pairs {
        map.insert(k.to_string(), v.to_string());
    }
    String::from_utf8(format_tracks(&map)).unwrap()
}

fn write_mset(path: &Path, body: &str) {
    fs::write(path, [MOCK_MARKER, body.as_bytes()].concat()).unwrap();
}

fn read_mset_doc(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    String::from_utf8(MOCK_MERGE_DAW.decode(&bytes).unwrap()).unwrap()
}

fn main_file(repo: &Repo) -> PathBuf {
    repo.root().join("Song.mset")
}

fn commit_file(
    repo: &Repo,
    path: &Path,
    branch: &str,
    content: &str,
    message: &str,
    kind: CommitKind,
) -> (String, ObjectId) {
    write_mset(path, content);
    repo.record_save(path).unwrap();
    let set_id = repo.sets().unwrap().into_keys().next().unwrap();
    let commit = repo.commit(&set_id, branch, message, "Ada", kind).unwrap();
    (set_id, commit)
}

fn not_open(_: &Path) -> bool {
    false
}

#[test]
fn commit_omits_merge_parent_when_none_and_serializes_camel_case_when_some() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1")]),
        "base",
        CommitKind::User,
    );

    // Non-merge commit omits "mergeParent" completely so hashes never change.
    let (_, raw_base) = repo.store().get(&base).unwrap();
    let base_json: serde_json::Value = serde_json::from_slice(&raw_base).unwrap();
    assert!(
        base_json.get("mergeParent").is_none(),
        "non-merge commit must omit mergeParent"
    );

    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v2"), ("bass", "v1")]),
        "main drums",
        CommitKind::User,
    );
    let (_, feat_head) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v1"), ("bass", "v2")]),
        "feat bass",
        CommitKind::User,
    );

    let MergeResult::Merged {
        commit: merge_id, ..
    } = repo.merge(&set, "main", "feat", "Ada", not_open).unwrap()
    else {
        panic!("expected clean merge");
    };

    let (_, raw_merge) = repo.store().get(&merge_id).unwrap();
    let merge_json: serde_json::Value = serde_json::from_slice(&raw_merge).unwrap();
    assert_eq!(
        merge_json.get("mergeParent").and_then(|v| v.as_str()),
        Some(feat_head.to_string().as_str())
    );
}

#[test]
fn merge_already_up_to_date_is_noop() {
    let (_dir, repo) = mock_repo();
    let (set, c1) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1")]),
        "c1",
        CommitKind::User,
    );
    repo.checkout_new_branch(&c1, "old").unwrap();
    let (_, c2) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v2")]),
        "c2",
        CommitKind::User,
    );

    let result = repo.merge(&set, "main", "old", "Ada", not_open).unwrap();
    assert_eq!(result, MergeResult::UpToDate { head: c2 });
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(c2));
    assert_eq!(read_mset_doc(&main_file(&repo)), doc(&[("drums", "v2")]));
}

#[test]
fn merge_fast_forward_advances_ref_and_materialises_file() {
    let (_dir, repo) = mock_repo();
    let (set, c1) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1")]),
        "c1",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&c1, "feat").unwrap();
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v2")]),
        "f1",
        CommitKind::User,
    );
    let (_, f2) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v2"), ("synth", "v1")]),
        "f2",
        CommitKind::User,
    );

    let result = repo.merge(&set, "main", "feat", "Ada", not_open).unwrap();
    assert_eq!(result, MergeResult::FastForward { head: f2 });
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(f2));
    assert_eq!(
        read_mset_doc(&main_file(&repo)),
        doc(&[("drums", "v2"), ("synth", "v1")])
    );
    assert!(!repo.working_changed(&set, "main").unwrap());
    assert!(repo.merge_state().unwrap().is_none());
}

#[test]
fn merge_clean_three_way_creates_two_parent_commit_and_dag_history() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();

    let (_, main_head) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v2"), ("bass", "v1")]),
        "edit drums",
        CommitKind::User,
    );
    let (_, feat_head) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v1"), ("bass", "v2"), ("synth", "v1")]),
        "edit bass and add synth",
        CommitKind::User,
    );

    let result = repo.merge(&set, "main", "feat", "Ada", not_open).unwrap();
    let MergeResult::Merged { commit, report } = result else {
        panic!("expected clean 3-way merge, got {result:?}");
    };

    assert_eq!(report.tracks_added_from_theirs, vec!["synth"]);
    assert_eq!(report.tracks_taken_from_theirs, vec!["bass"]);
    assert_eq!(report.tracks_kept_from_ours, vec!["drums"]);
    assert!(report.conflicts.is_empty());

    let merged_commit = repo.read_commit(&commit).unwrap();
    assert_eq!(merged_commit.parent, Some(main_head));
    assert_eq!(merged_commit.merge_parent, Some(feat_head));
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(commit));
    assert_eq!(
        read_mset_doc(&main_file(&repo)),
        doc(&[("drums", "v2"), ("bass", "v2"), ("synth", "v1")])
    );
    assert!(!repo.working_changed(&set, "main").unwrap());
    assert!(repo.merge_state().unwrap().is_none());

    let dag_ids: Vec<ObjectId> = repo
        .history_dag(&set, "main")
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert!(dag_ids.contains(&commit));
    assert!(dag_ids.contains(&main_head));
    assert!(dag_ids.contains(&feat_head));
    assert!(dag_ids.contains(&base));
}

#[test]
fn merge_conflict_persists_state_allows_pick_and_continue() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();

    let ours_doc = doc(&[("drums", "ours"), ("bass", "ours")]);
    let (_, main_head) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &ours_doc,
        "main changes",
        CommitKind::User,
    );
    let (_, feat_head) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "theirs"), ("bass", "theirs")]),
        "feat changes",
        CommitKind::User,
    );

    let result = repo.merge(&set, "main", "feat", "Ada", not_open).unwrap();
    let MergeResult::Conflicts { state, .. } = result else {
        panic!("expected conflicts, got {result:?}");
    };
    assert_eq!(state.base_commit, base);
    assert_eq!(state.ours_commit, main_head);
    assert_eq!(state.theirs_commit, feat_head);
    assert_eq!(state.conflicts.len(), 2);
    assert_eq!(repo.merge_state().unwrap(), Some(*state));
    assert!(repo.root().join(".dit").join(MERGE_STATE_FILE).exists());

    // Working file and branch ref MUST remain untouched while conflicted.
    assert_eq!(read_mset_doc(&main_file(&repo)), ours_doc);
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(main_head));

    // Simultaneous conflicting operations are refused.
    assert_eq!(
        repo.merge(&set, "main", "feat", "Ada", not_open)
            .unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.rebase(&set, "feat", "main", "Ada", not_open)
            .unwrap_err(),
        RepoError::MergeInProgress
    );

    // Unknown conflict key is refused.
    assert_eq!(
        repo.merge_pick("unknown", TrackPick::Ours).unwrap_err(),
        RepoError::UnknownConflictKey("unknown".into())
    );

    // Continuing without all picks is refused with the missing keys.
    let updated = repo.merge_pick("drums", TrackPick::Ours).unwrap();
    assert_eq!(updated.picks.get("drums"), Some(&TrackPick::Ours));
    assert_eq!(
        repo.merge_continue(None, not_open).unwrap_err(),
        RepoError::UnresolvedConflicts {
            keys: vec!["bass".into()],
        }
    );

    // Providing the remaining pick via override completes the merge.
    let mut overrides = BTreeMap::new();
    overrides.insert("bass".to_string(), TrackPick::Theirs);
    let MergeResult::Merged { commit, .. } =
        repo.merge_continue(Some(&overrides), not_open).unwrap()
    else {
        panic!("expected merge_continue to finish cleanly");
    };

    let merge_commit = repo.read_commit(&commit).unwrap();
    assert_eq!(merge_commit.parent, Some(main_head));
    assert_eq!(merge_commit.merge_parent, Some(feat_head));
    assert_eq!(
        read_mset_doc(&main_file(&repo)),
        doc(&[("drums", "ours"), ("bass", "theirs")])
    );
    assert!(repo.merge_state().unwrap().is_none());
    assert!(!repo.root().join(".dit").join(MERGE_STATE_FILE).exists());
}

#[test]
fn merge_abort_clears_state_and_leaves_ours_untouched() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    let ours_doc = doc(&[("drums", "ours")]);
    let (_, main_head) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &ours_doc,
        "main",
        CommitKind::User,
    );
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "theirs")]),
        "feat",
        CommitKind::User,
    );

    assert!(matches!(
        repo.merge(&set, "main", "feat", "Ada", not_open).unwrap(),
        MergeResult::Conflicts { .. }
    ));

    repo.merge_abort(not_open).unwrap();
    assert!(repo.merge_state().unwrap().is_none());
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(main_head));
    assert_eq!(read_mset_doc(&main_file(&repo)), ours_doc);
    assert_eq!(
        repo.merge_abort(not_open).unwrap_err(),
        RepoError::NoMergeInProgress
    );
}

#[test]
fn rebase_clean_multi_commit_replays_preserving_metadata() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();

    // main advances cleanly on a disjoint track.
    let (_, m1) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1"), ("synth", "v1")]),
        "add synth on main",
        CommitKind::User,
    );

    // feat has two commits to replay.
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v2"), ("bass", "v1")]),
        "punch up drums",
        CommitKind::User,
    );
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v2"), ("bass", "v2")]),
        "checkpoint bass",
        CommitKind::Checkpoint,
    );

    let result = repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap();
    let RebaseResult::Rebased { head, replayed } = result else {
        panic!("expected clean rebase, got {result:?}");
    };
    assert_eq!(replayed.len(), 2);
    assert_eq!(head, replayed[1]);
    assert_eq!(repo.read_ref(&set, "feat").unwrap(), Some(head));

    let first = repo.read_commit(&replayed[0]).unwrap();
    assert_eq!(first.parent, Some(m1));
    assert_eq!(first.merge_parent, None);
    assert_eq!(first.message, "punch up drums");
    assert_eq!(first.kind, CommitKind::User);
    assert_eq!(first.author, "Ada");

    let second = repo.read_commit(&replayed[1]).unwrap();
    assert_eq!(second.parent, Some(replayed[0]));
    assert_eq!(second.message, "checkpoint bass");
    assert_eq!(second.kind, CommitKind::Checkpoint);

    assert_eq!(
        read_mset_doc(&feat_file),
        doc(&[("drums", "v2"), ("bass", "v2"), ("synth", "v1")])
    );
    assert!(!repo.working_changed(&set, "feat").unwrap());
    assert!(repo.rebase_state().unwrap().is_none());
}

#[test]
fn rebase_mid_conflict_pick_and_continue_completes_remaining_queue() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();

    // main changes bass.
    let (_, m1) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "main_v2")]),
        "main bass",
        CommitKind::User,
    );

    // feat: F1 (clean: drums), F2 (conflicts on bass), F3 (clean: adds lead).
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "feat_v2"), ("bass", "v1")]),
        "f1 drums",
        CommitKind::User,
    );
    let (_, f2) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "feat_v2"), ("bass", "feat_v2")]),
        "f2 bass",
        CommitKind::User,
    );
    let f3_doc = doc(&[("drums", "feat_v2"), ("bass", "feat_v2"), ("lead", "v1")]);
    let (_, f3) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &f3_doc,
        "f3 lead",
        CommitKind::User,
    );

    let result = repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap();
    let RebaseResult::Conflicts { state, .. } = result else {
        panic!("expected mid-rebase conflict, got {result:?}");
    };
    assert_eq!(state.original_head, f3);
    assert_eq!(state.onto_commit, m1);
    assert_eq!(state.replayed_commits.len(), 1);
    assert_eq!(state.current_commit, f2);
    assert_eq!(state.remaining_commits, vec![f3]);
    assert_eq!(state.conflicts.len(), 1);
    assert_eq!(state.conflicts[0].key, "bass");
    assert!(repo.root().join(".dit").join(REBASE_STATE_FILE).exists());

    // Working file, branch ref, and working-changed status MUST remain at original_head while paused on conflict.
    assert_eq!(read_mset_doc(&feat_file), f3_doc);
    assert_eq!(repo.read_ref(&set, "feat").unwrap(), Some(f3));
    assert!(!repo.working_changed(&set, "feat").unwrap());

    // Concurrent merge or rebase is refused.
    assert_eq!(
        repo.merge(&set, "main", "feat", "Ada", not_open)
            .unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.rebase(&set, "feat", "main", "Ada", not_open)
            .unwrap_err(),
        RepoError::RebaseInProgress
    );

    // Pick Theirs (the replayed commit's bass) and continue.
    repo.rebase_pick("bass", TrackPick::Theirs).unwrap();
    let RebaseResult::Rebased { head, replayed } = repo.rebase_continue(None, not_open).unwrap()
    else {
        panic!("expected rebase_continue to finish cleanly");
    };
    assert_eq!(replayed.len(), 3);
    assert_eq!(head, replayed[2]);
    assert_eq!(repo.read_ref(&set, "feat").unwrap(), Some(head));
    assert_eq!(
        read_mset_doc(&feat_file),
        doc(&[("drums", "feat_v2"), ("bass", "feat_v2"), ("lead", "v1")])
    );
    assert!(repo.rebase_state().unwrap().is_none());
    assert!(!repo.working_changed(&set, "feat").unwrap());
}

#[test]
fn rebase_abort_restores_original_head_log_and_working_file() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "main_v2")]),
        "main bass",
        CommitKind::User,
    );

    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "feat_v2"), ("bass", "v1")]),
        "f1 drums",
        CommitKind::User,
    );
    let f2_doc = doc(&[("drums", "feat_v2"), ("bass", "feat_v2")]);
    let (_, f2) = commit_file(
        &repo,
        &feat_file,
        "feat",
        &f2_doc,
        "f2 bass",
        CommitKind::User,
    );
    let log_before = repo.log(&set, "feat").unwrap();

    assert!(matches!(
        repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap(),
        RebaseResult::Conflicts { .. }
    ));

    let restored = repo.rebase_abort(not_open).unwrap();
    assert_eq!(restored, f2);
    assert_eq!(repo.read_ref(&set, "feat").unwrap(), Some(f2));
    assert_eq!(read_mset_doc(&feat_file), f2_doc);
    assert_eq!(repo.log(&set, "feat").unwrap(), log_before);
    assert!(!repo.working_changed(&set, "feat").unwrap());
    assert!(repo.rebase_state().unwrap().is_none());
}

#[test]
fn rebase_refuses_merge_commit_cleanly() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1"), ("pad", "v1")]),
        "base",
        CommitKind::User,
    );
    let side_file = repo.checkout_new_branch(&base, "side").unwrap();
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();

    commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1"), ("bass", "v1"), ("pad", "main_v2")]),
        "main pad",
        CommitKind::User,
    );
    commit_file(
        &repo,
        &side_file,
        "side",
        &doc(&[("drums", "side_v2"), ("bass", "v1"), ("pad", "v1")]),
        "side drums",
        CommitKind::User,
    );
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v1"), ("bass", "feat_v2"), ("pad", "v1")]),
        "feat bass",
        CommitKind::User,
    );

    // Merge side into feat so feat has a merge commit above base.
    let MergeResult::Merged {
        commit: merge_commit,
        ..
    } = repo.merge(&set, "feat", "side", "Ada", not_open).unwrap()
    else {
        panic!("expected clean merge");
    };

    let err = repo
        .rebase(&set, "feat", "main", "Ada", not_open)
        .unwrap_err();
    assert_eq!(err, RepoError::CannotRebaseMergeCommit(merge_commit));
    assert!(repo.rebase_state().unwrap().is_none());
}

#[test]
fn lca_handles_merge_graphs_crisscross_disjoint_and_cycles() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("a", "1"), ("b", "1"), ("c", "1")]),
        "base",
        CommitKind::User,
    );
    let side_file = repo.checkout_new_branch(&base, "side").unwrap();

    let (_, a1) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("a", "2"), ("b", "1"), ("c", "1")]),
        "a1",
        CommitKind::User,
    );
    let (_, b1) = commit_file(
        &repo,
        &side_file,
        "side",
        &doc(&[("a", "1"), ("b", "2"), ("c", "1")]),
        "b1",
        CommitKind::User,
    );

    // Crisscross merge: main merges side (-> a2), and side merges main's a1 (-> b2).
    // Build a2 via Repo::merge, then construct b2 with parent=b1, merge_parent=a1.
    let MergeResult::Merged { commit: a2, .. } =
        repo.merge(&set, "main", "side", "Ada", not_open).unwrap()
    else {
        panic!("expected clean merge");
    };

    // Merge graph: after a2 (parent=a1, merge_parent=b1), a new commit on side (b3)
    // has LCA(a2, b3) == b1 (NOT base!).
    let (_, b3) = commit_file(
        &repo,
        &side_file,
        "side",
        &doc(&[("a", "1"), ("b", "2"), ("c", "2")]),
        "b3",
        CommitKind::User,
    );
    assert_eq!(repo.find_lca(&a2, &b3).unwrap(), b1);

    // True crisscross: b2 has parent=b1, merge_parent=a1.
    let b1_commit = repo.read_commit(&b1).unwrap();
    let b2_commit = Commit {
        set_id: set.clone(),
        branch: "side".into(),
        save: b1_commit.save,
        parent: Some(b1),
        merge_parent: Some(a1),
        message: "crisscross".into(),
        author: "Ada".into(),
        kind: CommitKind::User,
        at: b1_commit.at + 100,
    };
    let b2 = repo
        .store()
        .put(ObjectKind::Commit, &serde_json::to_vec(&b2_commit).unwrap())
        .unwrap();
    let crisscross_lca = repo.find_lca(&a2, &b2).unwrap();
    assert!(
        crisscross_lca == a1 || crisscross_lca == b1,
        "crisscross LCA must be one of the maximal common ancestors (a1 or b1), not base"
    );
    // Deterministic across calls.
    assert_eq!(repo.find_lca(&a2, &b2).unwrap(), crisscross_lca);

    // Disjoint root commit has no common ancestor.
    let disjoint = Commit {
        set_id: set.clone(),
        branch: "orphan".into(),
        save: b1_commit.save,
        parent: None,
        merge_parent: None,
        message: "orphan".into(),
        author: "Ada".into(),
        kind: CommitKind::User,
        at: b1_commit.at + 200,
    };
    let orphan_id = repo
        .store()
        .put(ObjectKind::Commit, &serde_json::to_vec(&disjoint).unwrap())
        .unwrap();
    assert_eq!(
        repo.find_lca(&a2, &orphan_id).unwrap_err(),
        RepoError::NoCommonAncestor
    );

    // Cycle safety: craft a self-referential commit object via content hash trick
    // isn't possible with SHA-256, so craft a diamond where the same parent id is
    // referenced as both `parent` and `merge_parent` and verify termination & deduplication.
    let dup_parent = Commit {
        set_id: set.clone(),
        branch: "dup".into(),
        save: b1_commit.save,
        parent: Some(a1),
        merge_parent: Some(a1),
        message: "dup".into(),
        author: "Ada".into(),
        kind: CommitKind::User,
        at: b1_commit.at + 300,
    };
    let dup_id = repo
        .store()
        .put(
            ObjectKind::Commit,
            &serde_json::to_vec(&dup_parent).unwrap(),
        )
        .unwrap();
    assert_eq!(repo.find_lca(&dup_id, &a2).unwrap(), a1);
    repo.write_ref(&set, "dup", &dup_id).unwrap();
    let dag = repo.history_dag(&set, "dup").unwrap();
    assert_eq!(dag.len(), 3); // dup -> a1 -> base, no duplicates
}

#[test]
fn live_open_guard_refuses_every_mutating_merge_and_rebase_call() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "ours")]),
        "main",
        CommitKind::User,
    );
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "theirs")]),
        "feat",
        CommitKind::User,
    );

    let main_path = main_file(&repo);
    let is_open_main = |p: &Path| p == main_path;
    let is_open_feat = |p: &Path| p == feat_file;

    // 1. merge refused when target is open.
    assert_eq!(
        repo.merge(&set, "main", "feat", "Ada", is_open_main)
            .unwrap_err(),
        RepoError::FileOpenInDaw {
            path: main_path.clone(),
        }
    );
    assert!(repo.merge_state().unwrap().is_none());

    // Enter conflict state while closed.
    assert!(matches!(
        repo.merge(&set, "main", "feat", "Ada", not_open).unwrap(),
        MergeResult::Conflicts { .. }
    ));
    repo.merge_pick("drums", TrackPick::Ours).unwrap();

    // 2. merge_continue refused when target is open; MERGE_STATE preserved.
    assert_eq!(
        repo.merge_continue(None, is_open_main).unwrap_err(),
        RepoError::FileOpenInDaw {
            path: main_path.clone(),
        }
    );
    assert!(repo.merge_state().unwrap().is_some());

    // 3. merge_abort refused when target is open; MERGE_STATE preserved.
    assert_eq!(
        repo.merge_abort(is_open_main).unwrap_err(),
        RepoError::FileOpenInDaw {
            path: main_path.clone(),
        }
    );
    assert!(repo.merge_state().unwrap().is_some());

    // Abort while closed to test rebase guards.
    repo.merge_abort(not_open).unwrap();

    // 4. rebase refused when target is open.
    assert_eq!(
        repo.rebase(&set, "feat", "main", "Ada", is_open_feat)
            .unwrap_err(),
        RepoError::FileOpenInDaw {
            path: feat_file.clone(),
        }
    );
    assert!(repo.rebase_state().unwrap().is_none());

    // Enter rebase conflict state while closed.
    assert!(matches!(
        repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap(),
        RebaseResult::Conflicts { .. }
    ));
    repo.rebase_pick("drums", TrackPick::Theirs).unwrap();

    // 5. rebase_continue refused when target is open; REBASE_STATE preserved.
    assert_eq!(
        repo.rebase_continue(None, is_open_feat).unwrap_err(),
        RepoError::FileOpenInDaw {
            path: feat_file.clone(),
        }
    );
    assert!(repo.rebase_state().unwrap().is_some());

    // 6. rebase_abort refused when target is open; REBASE_STATE preserved.
    assert_eq!(
        repo.rebase_abort(is_open_feat).unwrap_err(),
        RepoError::FileOpenInDaw {
            path: feat_file.clone(),
        }
    );
    assert!(repo.rebase_state().unwrap().is_some());
}

#[test]
fn merge_and_rebase_refuse_uncommitted_changes() {
    let (_dir, repo) = mock_repo();
    let (set, base) = commit_file(
        &repo,
        &main_file(&repo),
        "main",
        &doc(&[("drums", "v1")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v2")]),
        "feat",
        CommitKind::User,
    );

    // Write unrecorded edit directly to main's file.
    write_mset(&main_file(&repo), &doc(&[("drums", "dirty")]));

    assert_eq!(
        repo.merge(&set, "main", "feat", "Ada", not_open)
            .unwrap_err(),
        RepoError::UncommittedChanges {
            branch: "main".into(),
        }
    );
    assert_eq!(
        repo.rebase(&set, "main", "feat", "Ada", not_open)
            .unwrap_err(),
        RepoError::UncommittedChanges {
            branch: "main".into(),
        }
    );
}

#[test]
fn mutators_fail_while_merge_or_rebase_is_in_progress() {
    let (_dir, repo) = mock_repo();
    let main_path = main_file(&repo);
    let (set, base) = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "base")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "theirs")]),
        "feat",
        CommitKind::User,
    );
    let ours = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "ours")]),
        "main",
        CommitKind::User,
    )
    .1;

    // 1. Pause a merge on conflicts.
    assert!(matches!(
        repo.merge(&set, "main", "feat", "Ada", not_open).unwrap(),
        MergeResult::Conflicts { .. }
    ));

    assert_eq!(
        repo.record_save(&main_path).unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.commit(&set, "main", "blocked", "Ada", CommitKind::User)
            .unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.checkout_new_branch(&ours, "other").unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.create_branch(&set, "other2", Some(&ours)).unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.delete_branch(&set, "feat", false, not_open)
            .unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.rename_branch(&set, "feat", "feat2", not_open)
            .unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.rename_set(&set, &repo.root().join("Renamed.mset"), false)
            .unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.import_backups(&set, "main").unwrap_err(),
        RepoError::MergeInProgress
    );
    assert_eq!(
        repo.write_ref(&set, "main", &ours).unwrap_err(),
        RepoError::MergeInProgress
    );

    repo.merge_abort(not_open).unwrap();

    // 2. Pause a rebase on conflicts.
    assert!(matches!(
        repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap(),
        RebaseResult::Conflicts { .. }
    ));

    assert_eq!(
        repo.record_save(&feat_file).unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.commit(&set, "feat", "blocked", "Ada", CommitKind::User)
            .unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.checkout_new_branch(&ours, "other").unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.create_branch(&set, "other2", Some(&ours)).unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.delete_branch(&set, "feat", false, not_open)
            .unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.rename_branch(&set, "feat", "feat2", not_open)
            .unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.rename_set(&set, &repo.root().join("Renamed.mset"), false)
            .unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.import_backups(&set, "feat").unwrap_err(),
        RepoError::RebaseInProgress
    );
    assert_eq!(
        repo.write_ref(&set, "feat", &ours).unwrap_err(),
        RepoError::RebaseInProgress
    );
}

#[test]
fn merge_continue_refuses_to_clobber_intervening_disk_edit_or_moved_ref() {
    let (_dir, repo) = mock_repo();
    let main_path = main_file(&repo);
    let (set, base) = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "base")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    let feat_head = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "theirs")]),
        "feat",
        CommitKind::User,
    )
    .1;
    let ours_head = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "ours")]),
        "main",
        CommitKind::User,
    )
    .1;
    let original_bytes = fs::read(&main_path).unwrap();

    assert!(matches!(
        repo.merge(&set, "main", "feat", "Ada", not_open).unwrap(),
        MergeResult::Conflicts { .. }
    ));
    repo.merge_pick("drums", TrackPick::Theirs).unwrap();

    // Case 1: intervening disk edit while merge is paused must NOT be clobbered.
    let edited_bytes = [
        MOCK_MARKER,
        doc(&[("drums", "user-unsaved-edit")]).as_bytes(),
    ]
    .concat();
    fs::write(&main_path, &edited_bytes).unwrap();
    let err = repo.merge_continue(None, not_open).unwrap_err();
    assert!(
        matches!(err, RepoError::OperationStateStale { .. }),
        "expected OperationStateStale on dirty working file, got {err:?}"
    );
    assert_eq!(fs::read(&main_path).unwrap(), edited_bytes);
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(ours_head));
    assert!(repo.merge_state().unwrap().is_some());

    // Restore disk bytes, then simulate an intervening ref move.
    fs::write(&main_path, &original_bytes).unwrap();
    let ref_path = repo.root().join(".dit/refs/sets").join(&set).join("main");
    fs::write(&ref_path, format!("{feat_head}\n")).unwrap();
    let err = repo.merge_continue(None, not_open).unwrap_err();
    assert!(
        matches!(err, RepoError::OperationStateStale { .. }),
        "expected OperationStateStale on moved branch head, got {err:?}"
    );
    assert_eq!(repo.read_ref(&set, "main").unwrap(), Some(feat_head));
    assert!(repo.merge_state().unwrap().is_some());
}

#[test]
fn rebase_continue_and_abort_refuse_to_clobber_intervening_edits_or_commits() {
    let (_dir, repo) = mock_repo();
    let main_path = main_file(&repo);
    let (set, base) = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "base")]),
        "base",
        CommitKind::User,
    );
    let feat_file = repo.checkout_new_branch(&base, "feat").unwrap();
    let feat_head = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "feat")]),
        "feat",
        CommitKind::User,
    )
    .1;
    let main_head = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "main")]),
        "main",
        CommitKind::User,
    )
    .1;
    let original_bytes = fs::read(&feat_file).unwrap();

    assert!(matches!(
        repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap(),
        RebaseResult::Conflicts { .. }
    ));
    repo.rebase_pick("drums", TrackPick::Theirs).unwrap();

    // Case 1: intervening disk edit while rebase is paused.
    let edited_bytes = [
        MOCK_MARKER,
        doc(&[("drums", "intervening-work")]).as_bytes(),
    ]
    .concat();
    fs::write(&feat_file, &edited_bytes).unwrap();

    let err = repo.rebase_continue(None, not_open).unwrap_err();
    assert!(
        matches!(err, RepoError::OperationStateStale { .. }),
        "expected OperationStateStale from rebase_continue, got {err:?}"
    );
    assert_eq!(fs::read(&feat_file).unwrap(), edited_bytes);
    assert!(repo.rebase_state().unwrap().is_some());

    let err = repo.rebase_abort(not_open).unwrap_err();
    assert!(
        matches!(err, RepoError::OperationStateStale { .. }),
        "expected OperationStateStale from rebase_abort, got {err:?}"
    );
    assert_eq!(fs::read(&feat_file).unwrap(), edited_bytes);
    assert!(repo.rebase_state().unwrap().is_some());

    // Case 2: intervening ref move (and extra log line) must not be overwritten or truncated.
    fs::write(&feat_file, &original_bytes).unwrap();
    let ref_path = repo.root().join(".dit/refs/sets").join(&set).join("feat");
    fs::write(&ref_path, format!("{main_head}\n")).unwrap();
    let log_path = repo.root().join(".dit/logs").join(&set).join("feat");
    let orig_log = fs::read_to_string(&log_path).unwrap();
    let first_line = orig_log.lines().next().unwrap();
    let extended_log = format!("{orig_log}{first_line}\n");
    fs::write(&log_path, &extended_log).unwrap();

    assert!(matches!(
        repo.rebase_continue(None, not_open).unwrap_err(),
        RepoError::OperationStateStale { .. }
    ));
    assert!(matches!(
        repo.rebase_abort(not_open).unwrap_err(),
        RepoError::OperationStateStale { .. }
    ));
    assert_eq!(repo.read_ref(&set, "feat").unwrap(), Some(main_head));
    assert_eq!(fs::read_to_string(&log_path).unwrap(), extended_log);

    // Restoring ref/log/file lets normal abort succeed cleanly back to feat_head.
    fs::write(&ref_path, format!("{feat_head}\n")).unwrap();
    fs::write(&log_path, &orig_log).unwrap();
    assert_eq!(repo.rebase_abort(not_open).unwrap(), feat_head);
    assert!(repo.rebase_state().unwrap().is_none());

    // Force-abort overrides stale working-file state while still respecting is_open.
    assert!(matches!(
        repo.rebase(&set, "feat", "main", "Ada", not_open).unwrap(),
        RebaseResult::Conflicts { .. }
    ));
    assert!(
        repo.rebase_state()
            .unwrap()
            .unwrap()
            .working_file_fingerprint
            .is_some()
    );
    fs::write(&feat_file, &edited_bytes).unwrap();
    assert_eq!(
        repo.rebase_abort_force(|_| true).unwrap_err(),
        RepoError::FileOpenInDaw {
            path: feat_file.clone(),
        }
    );
    assert_eq!(repo.rebase_abort_force(not_open).unwrap(), feat_head);
    assert!(repo.rebase_state().unwrap().is_none());
    assert_eq!(fs::read(&feat_file).unwrap(), original_bytes);
}

#[test]
fn fast_forward_merge_and_rebase_keep_saves_since_commit_zero() {
    let (_dir, repo) = mock_repo();
    let main_path = main_file(&repo);
    let (set, c1) = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "v1")]),
        "c1",
        CommitKind::User,
    );
    let (set2, c2) = commit_file(
        &repo,
        &main_path,
        "main",
        &doc(&[("drums", "v2")]),
        "c2",
        CommitKind::User,
    );
    assert_eq!(set, set2);

    let feat_file = repo.checkout_new_branch(&c2, "feat").unwrap();
    let feat_head = commit_file(
        &repo,
        &feat_file,
        "feat",
        &doc(&[("drums", "v3")]),
        "feat-v3",
        CommitKind::User,
    )
    .1;

    // 1. Fast-forward merge `feat` into `main`.
    assert_eq!(
        repo.merge(&set, "main", "feat", "Ada", not_open).unwrap(),
        MergeResult::FastForward { head: feat_head }
    );
    assert_eq!(
        repo.saves_since_commit(&set, "main").unwrap(),
        0,
        "fast-forward merge must not desync main's log from head.save"
    );
    assert!(!repo.working_changed(&set, "main").unwrap());

    // 2. Fast-forward rebase `rb` (at c1) onto `main` (at feat_head).
    let rb_file = repo.checkout_new_branch(&c1, "rb").unwrap();
    // Record rb's initial save so rb has a non-empty log.
    repo.record_save(&rb_file).unwrap();
    assert_eq!(
        repo.rebase(&set, "rb", "main", "Ada", not_open).unwrap(),
        RebaseResult::FastForward { head: feat_head }
    );
    assert_eq!(
        repo.saves_since_commit(&set, "rb").unwrap(),
        0,
        "fast-forward rebase must not desync rb's log from head.save"
    );
    assert!(!repo.working_changed(&set, "rb").unwrap());
}

/// Two computers on one remote both committed. The second, a clone that holds no content for the older saves, replays
/// its commit on the remote's and pushes.
#[cfg(feature = "remote")]
#[test]
fn a_clone_rebased_onto_the_remote_pushes_its_own_commits_alone() {
    use crate::remote::{FolderRemote, PushOptions, clone_from, fetch_from, push_to};

    let (dir, first) = mock_repo();
    let commit = |repo: &Repo, tracks: &[(&str, &str)], message: &str| {
        let (set, id) = commit_file(
            repo,
            &main_file(repo),
            "main",
            &doc(tracks),
            message,
            CommitKind::User,
        );
        (set, id)
    };
    let remote = FolderRemote::init(&dir.path().join("hub.dit"), "mock-merge", None).unwrap();
    let push = |repo: &Repo| push_to(repo, &remote, &PushOptions::default());
    commit(&first, &[("drums", "v0"), ("bass", "v0")], "older");
    let (set, _) = commit(&first, &[("drums", "v1"), ("bass", "v1")], "base");
    push(&first).unwrap();

    let copy = dir.path().join("Copy Project");
    clone_from(&remote, &copy, &MOCK_MERGE_DAW, &mut |_| {}).unwrap();
    let second = Repo::open(
        &copy,
        &crate::daw::Registry::new(vec![&MOCK_MERGE_DAW]).unwrap(),
    )
    .unwrap();
    let (_, theirs) = commit(&first, &[("drums", "v2"), ("bass", "v1")], "drums");
    push(&first).unwrap();
    commit(&second, &[("drums", "v1"), ("bass", "v2")], "bass");
    assert!(push(&second).is_err(), "not a fast-forward");

    fetch_from(&second, &remote, Some(&set), &mut |_| {}).unwrap();
    second.create_branch(&set, "hub", Some(&theirs)).unwrap();
    let result = second.rebase(&set, "main", "hub", "Ada", not_open).unwrap();
    let RebaseResult::Rebased { head, .. } = result else {
        panic!("expected clean rebase, got {result:?}");
    };
    second.delete_branch(&set, "hub", true, |_| false).unwrap();
    second.rebased_onto_remote(&set, "main", theirs).unwrap();

    let report = push(&second).unwrap();
    assert_eq!(report.branches[0].commits, 1);
    assert_eq!(remote.read_ref(&set, "main").unwrap(), Some(head));
    assert_eq!(second.read_commit(&head).unwrap().parent, Some(theirs));
}
