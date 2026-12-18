//! Mock-hub integration tests for `clone`, `fetch`, `pull`, `restore_into`,
//! wire-contract endpoints (`get_repo`, `get_commit`, `list_session_commits`,
//! `rename_branch`, `delete_branch`, `rename_set`) and R1 helpers
//! (`resolve_project`, `bind_to_project`, `assign_track_by_title`,
//! `link_set_track`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::get_repo;
use super::hub::{delete_branch, get_commit, rename_branch, rename_set};
use super::push::pending;
use super::restore::{Progress, RestoreError, restore_into};
use super::sync::{
    PullOptions, PullOutcome, SiblingReason, SyncError, SyncProgress, clone, default_clone_dir,
    fetch, pull,
};
use super::test_support::*;
use crate::repo::test_support::*;
use crate::repo::{RemoteBinding, Repo};
use crate::store::{ObjectId, ObjectRead, Store};

const REPO_ID: i64 = 7;
const PROJECT_ID: i64 = 42;

#[derive(Clone)]
struct MockBranch {
    name: String,
    head: Option<ObjectId>,
    save: Option<ObjectId>,
    commit_id: i64,
    message: String,
}

#[derive(Clone)]
struct MockSet {
    dit_set_id: String,
    session_id: i64,
    session_name: String,
    relative_path: String,
    current_branch: Option<String>,
    branches: Vec<MockBranch>,
    commits: Vec<Value>,
}

struct MockHubState {
    repo_name: String,
    push_samples: bool,
    sets: Vec<MockSet>,
    commit_records: HashMap<i64, Value>,
    stores: Vec<Store>,
    hidden_objects: HashSet<ObjectId>,
}

impl MockHubState {
    fn from_repo(repo: &Repo, repo_name: &str) -> Self {
        let mut state = MockHubState {
            repo_name: repo_name.to_string(),
            push_samples: true,
            sets: Vec::new(),
            commit_records: HashMap::new(),
            stores: vec![repo.store().clone()],
            hidden_objects: HashSet::new(),
        };
        state.sync_from_repo(repo);
        state
    }

    fn sync_from_repo(&mut self, repo: &Repo) {
        self.stores.push(repo.store().clone());
        self.sets.clear();
        self.commit_records.clear();

        let mut next_commit_id = 1000i64;

        for (session_id, (set_id, main_rel)) in (100i64..).zip(repo.sets().unwrap()) {
            let session_name = Path::new(&main_rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Set")
                .to_string();

            let mut branches = Vec::new();
            let mut commit_rows = Vec::new();
            let mut seen_commits = HashSet::new();

            for info in repo.list_branches(&set_id).unwrap() {
                let history = repo.history_dag(&set_id, &info.name).unwrap();
                let mut tip_id = 0;
                let mut tip_msg = String::new();
                for entry in &history {
                    if seen_commits.insert(entry.id) {
                        let cid = next_commit_id;
                        next_commit_id += 1;
                        if info.head == Some(entry.id) {
                            tip_id = cid;
                            tip_msg = entry.commit.message.clone();
                        }
                        let row = json!({
                            "id": cid,
                            "hash": entry.id.to_string(),
                            "parentHash": entry.commit.parent.map(|p| p.to_string()),
                            "mergeParentHash": entry.commit.merge_parent.map(|p| p.to_string()),
                            "saveHash": entry.commit.save.to_string(),
                            "branch": entry.commit.branch,
                            "message": entry.commit.message,
                            "kind": entry.commit.kind,
                            "committedAt": "2026-11-29T00:00:00.000Z",
                            "author": entry.commit.author,
                            "machineName": "Studio iMac",
                        });
                        commit_rows.push(row);

                        let record = json!({
                            "id": cid,
                            "hash": entry.id.to_string(),
                            "parentHash": entry.commit.parent.map(|p| p.to_string()),
                            "mergeParentHash": entry.commit.merge_parent.map(|p| p.to_string()),
                            "saveHash": entry.commit.save.to_string(),
                            "message": entry.commit.message,
                            "kind": entry.commit.kind,
                            "committedAt": "2026-11-29T00:00:00.000Z",
                            "branch": entry.commit.branch,
                            "ditSetId": set_id,
                            "repoId": REPO_ID,
                            "repoName": self.repo_name,
                            "projectId": PROJECT_ID,
                            "sessionId": session_id,
                            "sessionName": session_name,
                        });
                        self.commit_records.insert(cid, record);
                    } else if info.head == Some(entry.id)
                        && let Some((cid, rec)) = self
                            .commit_records
                            .iter()
                            .find(|(_, v)| v["hash"] == entry.id.to_string())
                    {
                        tip_id = *cid;
                        tip_msg = rec["message"].as_str().unwrap_or_default().to_string();
                    }
                }

                let tip_save = info
                    .head
                    .map(|h| repo.read_commit(&h).unwrap().save)
                    .or_else(|| repo.log(&set_id, &info.name).unwrap().pop());

                branches.push(MockBranch {
                    name: info.name,
                    head: info.head,
                    save: tip_save,
                    commit_id: tip_id,
                    message: tip_msg,
                });
            }

            self.sets.push(MockSet {
                dit_set_id: set_id,
                session_id,
                session_name,
                relative_path: main_rel,
                current_branch: Some("main".to_string()),
                branches,
                commits: commit_rows,
            });
        }
    }

    fn commit_id_for_hash(&self, hash: &ObjectId) -> i64 {
        self.commit_records
            .iter()
            .find(|(_, v)| v["hash"] == hash.to_string())
            .map(|(id, _)| *id)
            .expect("commit hash registered in mock hub")
    }

    fn serve(&self, req: &Recorded) -> Reply {
        let path = req.path_only();
        if path == format!("/api/dit/v1/repos/{REPO_ID}") {
            let sets: Vec<Value> = self
                .sets
                .iter()
                .map(|s| {
                    let branches: Vec<Value> = s
                        .branches
                        .iter()
                        .map(|b| {
                            json!({
                                "name": b.name,
                                "headCommitHash": b.head.map(|h| h.to_string()),
                                "saveHash": b.save.map(|h| h.to_string()),
                                "tip": b.head.map(|_| json!({
                                    "commitId": b.commit_id,
                                    "message": b.message,
                                    "committedAt": "2026-11-29T00:00:00.000Z",
                                })),
                            })
                        })
                        .collect();
                    json!({
                        "ditSetId": s.dit_set_id,
                        "sessionId": s.session_id,
                        "sessionName": s.session_name,
                        "relativePath": s.relative_path,
                        "currentBranch": s.current_branch,
                        "branches": branches,
                    })
                })
                .collect();
            return Reply::json(
                200,
                json!({
                    "id": REPO_ID,
                    "projectId": PROJECT_ID,
                    "name": self.repo_name,
                    "sets": sets,
                    "pushSamples": self.push_samples,
                    "pushSamplesForced": false,
                })
                .to_string(),
            );
        }

        if let Some(id_str) = path.strip_prefix("/api/dit/v1/commits/") {
            let id: i64 = id_str.parse().unwrap();
            return match self.commit_records.get(&id) {
                Some(rec) => Reply::json(200, rec.to_string()),
                None => Reply::json(404, json!({"error": "Not found"}).to_string()),
            };
        }

        if let Some(rest) = path.strip_prefix("/api/sessions/")
            && let Some(id_str) = rest.strip_suffix("/commits")
        {
            let sid: i64 = id_str.parse().unwrap();
            if let Some(set) = self.sets.iter().find(|s| s.session_id == sid) {
                return Reply::json(200, json!(set.commits).to_string());
            }
            return Reply::json(404, json!({"error": "Session not found"}).to_string());
        }

        if path == format!("/api/dit/v1/repos/{REPO_ID}/objects/fetch") {
            let body = req.json();
            let mut asked = Vec::new();
            for h in body["hashes"].as_array().unwrap() {
                let id: ObjectId = h.as_str().unwrap().parse().unwrap();
                if !asked.contains(&id) {
                    asked.push(id);
                }
            }
            let mut out = Vec::new();
            let mut missing = Vec::new();
            for id in asked {
                if self.hidden_objects.contains(&id) {
                    missing.push(id.to_string());
                    continue;
                }
                let found = self
                    .stores
                    .iter()
                    .rev()
                    .find_map(|store| store.get(&id).ok().map(|(kind, _)| (store, kind)));
                match found {
                    Some((store, kind)) => {
                        let frame = store.raw(&id).unwrap();
                        out.extend_from_slice(id.as_bytes());
                        out.push(kind.as_byte());
                        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
                        out.extend_from_slice(&frame);
                    }
                    None => missing.push(id.to_string()),
                }
            }
            if !missing.is_empty() {
                return Reply::json(
                    409,
                    json!({
                        "error": "Missing objects",
                        "code": "objects_missing",
                        "details": { "hashes": missing },
                    })
                    .to_string(),
                );
            }
            return Reply::bytes(200, out);
        }

        Reply::json(
            404,
            json!({"error": format!("unhandled {path}")}).to_string(),
        )
    }
}

fn start_hub(state: Arc<Mutex<MockHubState>>) -> MockServer {
    MockServer::route(move |req| state.lock().unwrap().serve(req))
}

#[test]
fn clone_materialises_sets_branches_and_pushed_samples_skips_managed_and_refuses_non_empty() {
    let (_src_root, src) = repo();

    // Add two project samples under Samples/: one will be pushed on hub, one hidden (unpushed).
    let samples_dir = src.root().join("Samples/Imported");
    fs::create_dir_all(&samples_dir).unwrap();
    fs::write(samples_dir.join("kick.wav"), b"RIFF-KICK-BYTES").unwrap();
    fs::write(samples_dir.join("unpushed.wav"), b"RIFF-UNPUSHED-BYTES").unwrap();

    let doc_v1 = format!(
        "{}\n<sample kind=\"project\" path=\"kick.wav\" rel=\"Samples/Imported/kick.wav\"/>\n<sample kind=\"project\" path=\"unpushed.wav\" rel=\"Samples/Imported/unpushed.wav\"/>",
        xml(1, 2, "v1")
    );
    save_main(&src, &doc_v1);
    let set = set_id(&src);
    let c1 = user_commit(&src, &set, "main", "initial");

    // Create a second branch with its own commit.
    let alt_path = src.create_branch(&set, "alt", Some(&c1)).unwrap();
    write_set(&alt_path, &xml(1, 2, "alt-v2"));
    src.record_save(&alt_path).unwrap().unwrap();
    let c_alt = user_commit(&src, &set, "alt", "alt mix");

    let main_save = src.read_save(&src.read_commit(&c1).unwrap().save).unwrap();
    let unpushed_sample_obj = main_save
        .samples
        .iter()
        .find(|s| s.relative.as_deref() == Some("Samples/Imported/unpushed.wav"))
        .and_then(|s| s.object)
        .unwrap();

    let mut hub_state = MockHubState::from_repo(&src, "Midnight Drive");
    hub_state.hidden_objects.insert(unpushed_sample_obj);
    // Inject Backup/, Freeze/ and Recorded/ sets that clone MUST skip.
    for (id, name, rel) in [
        (
            "deadbeef12345678",
            "OldBackup",
            "Backup/Song [2026-01-01].tset",
        ),
        ("deadbeef12345679", "Frozen", "Freeze/Bounce.tset"),
        ("deadbeef12345680", "Take1", "Recorded/Take1.tset"),
    ] {
        hub_state.sets.push(MockSet {
            dit_set_id: id.into(),
            session_id: 999,
            session_name: name.into(),
            relative_path: rel.into(),
            current_branch: Some("main".into()),
            branches: Vec::new(),
            commits: Vec::new(),
        });
    }

    let server = start_hub(Arc::new(Mutex::new(hub_state)));
    let remote = remote_to(&server);

    // Non-empty colliding destination is refused without touching its contents.
    let dst_root = tempfile::tempdir().unwrap();
    let busy_dir = default_clone_dir(dst_root.path(), "Midnight Drive");
    assert_eq!(busy_dir, dst_root.path().join("Midnight Drive Project"));
    fs::create_dir_all(&busy_dir).unwrap();
    fs::write(busy_dir.join("existing.txt"), b"keep me").unwrap();
    assert!(matches!(
        clone(&remote, REPO_ID, &busy_dir, &TEST_DAW, &mut |_| {}),
        Err(SyncError::DestinationExists(_))
    ));
    assert_eq!(fs::read(busy_dir.join("existing.txt")).unwrap(), b"keep me");

    // Clean destination clones everything cleanly.
    let clean_parent = tempfile::tempdir().unwrap();
    let target = default_clone_dir(clean_parent.path(), "Midnight Drive");
    let mut saw_writing = false;
    let report = clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |step| {
        if step == SyncProgress::Writing {
            saw_writing = true;
        }
    })
    .unwrap();

    assert!(saw_writing);
    assert_eq!(report.repo_id, REPO_ID);
    assert_eq!(report.sets.len(), 1);
    assert_eq!(
        report.skipped_sets,
        vec![
            "Backup/Song [2026-01-01].tset",
            "Freeze/Bounce.tset",
            "Recorded/Take1.tset",
        ]
    );
    assert_eq!(report.samples_materialized, 1);

    let cloned = Repo::open(&target, &registry()).unwrap();
    assert_eq!(
        cloned.remote_binding().unwrap(),
        Some(RemoteBinding {
            instance: server.url.clone(),
            repo: REPO_ID,
        })
    );
    assert_eq!(cloned.read_ref(&set, "main").unwrap(), Some(c1));
    assert_eq!(cloned.read_ref(&set, "alt").unwrap(), Some(c_alt));
    assert_eq!(cloned.read_remote_ref(&set, "main").unwrap(), Some(c1));
    assert_eq!(cloned.read_remote_ref(&set, "alt").unwrap(), Some(c_alt));
    assert!(!cloned.working_changed(&set, "main").unwrap());
    assert!(!cloned.working_changed(&set, "alt").unwrap());
    let pushed = cloned.pushed(&set).unwrap().unwrap();
    // `alt` has no missing samples, so its samples cursor advances; `main` is
    // missing `unpushed.wav` on the hub, so its samples cursor stays unset.
    assert_eq!(pushed.branches["alt"].samples, Some(c_alt));
    assert_eq!(pushed.branches["main"].samples, None);
    let pending_items = pending(&cloned, None).unwrap();
    assert!(pending_items.iter().all(|p| p.saves == 0 && p.commits == 0));

    // Pushed sample materialised; unpushed sample skipped gracefully.
    assert_eq!(
        fs::read(target.join("Samples/Imported/kick.wav")).unwrap(),
        b"RIFF-KICK-BYTES"
    );
    assert!(!target.join("Samples/Imported/unpushed.wav").exists());
    // DAW project folder markers are scaffolded so the DAW treats the clone as a real project.
    assert!(target.join("Test Project Info").is_dir());
    // Backup set was NOT materialised.
    assert!(!target.join("Backup").exists());
}

#[test]
fn fetch_updates_remote_refs_without_touching_working_files() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "v1"));
    let set = set_id(&src);
    let c1 = user_commit(&src, &set, "main", "v1");

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "Song")));
    let server = start_hub(Arc::clone(&state));
    let remote = remote_to(&server);

    // Clone v1 locally.
    let dst_root = tempfile::tempdir().unwrap();
    let dst_dir = default_clone_dir(dst_root.path(), "Song");
    clone(&remote, REPO_ID, &dst_dir, &TEST_DAW, &mut |_| {}).unwrap();
    let local = Repo::open(&dst_dir, &registry()).unwrap();
    let before_bytes = fs::read(dst_dir.join("Song.tset")).unwrap();

    // Another machine pushes v2 to the hub.
    save_main(&src, &xml(1, 2, "v2-remote"));
    let c2 = user_commit(&src, &set, "main", "v2");
    state.lock().unwrap().sync_from_repo(&src);

    let report = fetch(&local, &remote, None, &mut |_| {}).unwrap();
    assert_eq!(report.sets_checked, 1);
    assert_eq!(report.updated_refs.len(), 1);
    assert_eq!(report.updated_refs[0].old_commit, Some(c1));
    assert_eq!(report.updated_refs[0].new_commit, c2);
    assert!(report.objects_fetched > 0);

    // Remote tracking ref updated, commit object fetched, but local ref & working file untouched!
    assert_eq!(local.read_remote_ref(&set, "main").unwrap(), Some(c2));
    assert_eq!(local.read_ref(&set, "main").unwrap(), Some(c1));
    assert!(local.store().contains(&c2));
    assert_eq!(fs::read(dst_dir.join("Song.tset")).unwrap(), before_bytes);

    // Second fetch is a no-op.
    let second = fetch(&local, &remote, None, &mut |_| {}).unwrap();
    assert!(second.updated_refs.is_empty());
    assert_eq!(second.objects_fetched, 0);
}

#[test]
fn pull_fast_forwards_when_clean_and_writes_hub_sibling_when_dirty_diverged_or_open() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "v1"));
    let set = set_id(&src);
    let c1 = user_commit(&src, &set, "main", "v1");

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "Song")));
    let server = start_hub(Arc::clone(&state));
    let remote = remote_to(&server);

    let opts = PullOptions {
        date_override: Some("2026-11-29".into()),
        ..Default::default()
    };

    // Clone 3 independent local copies at v1.
    let tmp_clean = tempfile::tempdir().unwrap();
    let dir_clean = default_clone_dir(tmp_clean.path(), "Song");
    clone(&remote, REPO_ID, &dir_clean, &TEST_DAW, &mut |_| {}).unwrap();

    let tmp_dirty = tempfile::tempdir().unwrap();
    let dir_dirty = default_clone_dir(tmp_dirty.path(), "Song");
    clone(&remote, REPO_ID, &dir_dirty, &TEST_DAW, &mut |_| {}).unwrap();

    let tmp_open = tempfile::tempdir().unwrap();
    let dir_open = default_clone_dir(tmp_open.path(), "Song");
    clone(&remote, REPO_ID, &dir_open, &TEST_DAW, &mut |_| {}).unwrap();

    let tmp_div = tempfile::tempdir().unwrap();
    let dir_div = default_clone_dir(tmp_div.path(), "Song");
    clone(&remote, REPO_ID, &dir_div, &TEST_DAW, &mut |_| {}).unwrap();

    // Hub advances to v2.
    save_main(&src, &xml(1, 2, "v2-from-hub"));
    let c2 = user_commit(&src, &set, "main", "v2");
    state.lock().unwrap().sync_from_repo(&src);

    // 1. Clean + not open -> fast-forwards in place!
    let clean_repo = Repo::open(&dir_clean, &registry()).unwrap();
    let clean_res = pull(&clean_repo, &remote, &opts, |_| false, &mut |_| {}).unwrap();
    assert_eq!(
        clean_res.outcomes,
        vec![PullOutcome::FastForwarded {
            set_id: set.clone(),
            branch: "main".into(),
            file: clean_repo.root().join("Song.tset"),
            from: Some(c1),
            to: c2,
        }]
    );
    assert_eq!(clean_repo.read_ref(&set, "main").unwrap(), Some(c2));
    assert_eq!(
        fs::read(clean_repo.root().join("Song.tset")).unwrap(),
        [MARKER, xml(1, 2, "v2-from-hub").as_bytes()].concat()
    );
    assert!(!clean_repo.working_changed(&set, "main").unwrap());

    // 2. Dirty local edits on disk -> NEVER overwrites, writes `@hub-2026-11-29.tset`.
    let dirty_repo = Repo::open(&dir_dirty, &registry()).unwrap();
    let dirty_file = dirty_repo.root().join("Song.tset");
    write_set(&dirty_file, &xml(1, 2, "my-unsaved-local-edit"));
    let dirty_res = pull(&dirty_repo, &remote, &opts, |_| false, &mut |_| {}).unwrap();
    assert_eq!(
        dirty_res.outcomes,
        vec![PullOutcome::SiblingWritten {
            set_id: set.clone(),
            branch: "main".into(),
            file: dirty_file.clone(),
            sibling: dirty_repo.root().join("Song @hub-2026-11-29.tset"),
            reason: SiblingReason::LocalEdits,
            local: Some(c1),
            remote: c2,
        }]
    );
    assert_eq!(
        fs::read(&dirty_file).unwrap(),
        [MARKER, xml(1, 2, "my-unsaved-local-edit").as_bytes()].concat()
    );
    assert_eq!(
        fs::read(dirty_repo.root().join("Song @hub-2026-11-29.tset")).unwrap(),
        [MARKER, xml(1, 2, "v2-from-hub").as_bytes()].concat()
    );
    assert_eq!(dirty_repo.read_ref(&set, "main").unwrap(), Some(c1));

    // 3. Open in Live -> NEVER overwrites even though clean; repeated pull adds `-2` suffix.
    let open_repo = Repo::open(&dir_open, &registry()).unwrap();
    let open_file = open_repo.root().join("Song.tset");
    let open_res1 = pull(&open_repo, &remote, &opts, |p| p == open_file, &mut |_| {}).unwrap();
    assert_eq!(
        open_res1.outcomes,
        vec![PullOutcome::SiblingWritten {
            set_id: set.clone(),
            branch: "main".into(),
            file: open_file.clone(),
            sibling: open_repo.root().join("Song @hub-2026-11-29.tset"),
            reason: SiblingReason::OpenInDaw,
            local: Some(c1),
            remote: c2,
        }]
    );
    assert_eq!(
        fs::read(&open_file).unwrap(),
        [MARKER, xml(1, 2, "v1").as_bytes()].concat()
    );
    let open_res2 = pull(&open_repo, &remote, &opts, |p| p == open_file, &mut |_| {}).unwrap();
    assert_eq!(
        open_res2.outcomes,
        vec![PullOutcome::SiblingWritten {
            set_id: set.clone(),
            branch: "main".into(),
            file: open_file,
            sibling: open_repo.root().join("Song @hub-2026-11-29-2.tset"),
            reason: SiblingReason::OpenInDaw,
            local: Some(c1),
            remote: c2,
        }]
    );

    // 4. Diverged local commit -> NEVER overwrites, writes sibling with Diverged reason.
    let div_repo = Repo::open(&dir_div, &registry()).unwrap();
    let div_file = div_repo.root().join("Song.tset");
    write_set(&div_file, &xml(1, 2, "local-diverged"));
    div_repo.record_save(&div_file).unwrap().unwrap();
    let c_local = user_commit(&div_repo, &set, "main", "local fork");
    let div_res = pull(&div_repo, &remote, &opts, |_| false, &mut |_| {}).unwrap();
    assert_eq!(
        div_res.outcomes,
        vec![PullOutcome::SiblingWritten {
            set_id: set.clone(),
            branch: "main".into(),
            file: div_file.clone(),
            sibling: div_repo.root().join("Song @hub-2026-11-29.tset"),
            reason: SiblingReason::Diverged,
            local: Some(c_local),
            remote: c2,
        }]
    );
    assert_eq!(div_repo.read_ref(&set, "main").unwrap(), Some(c_local));
    assert_eq!(
        fs::read(&div_file).unwrap(),
        [MARKER, xml(1, 2, "local-diverged").as_bytes()].concat()
    );

    // 5. Local strictly ahead of hub -> Ahead (neither overwrites nor writes a sibling).
    let ahead_file = clean_repo.root().join("Song.tset");
    write_set(&ahead_file, &xml(1, 2, "v3-local-ahead"));
    clean_repo.record_save(&ahead_file).unwrap().unwrap();
    let c3_local = user_commit(&clean_repo, &set, "main", "local ahead");
    let ahead_res = pull(&clean_repo, &remote, &opts, |_| false, &mut |_| {}).unwrap();
    assert_eq!(
        ahead_res.outcomes,
        vec![PullOutcome::Ahead {
            set_id: set.clone(),
            branch: "main".into(),
            local: c3_local,
            remote: c2,
        }]
    );
    assert!(!clean_repo.root().join("Song @hub-2026-11-29.tset").exists());

    // 6. New remote branch -> Created and tracked locally.
    let alt_src = src.create_branch(&set, "club", Some(&c2)).unwrap();
    write_set(&alt_src, &xml(1, 2, "club-mix-remote"));
    src.record_save(&alt_src).unwrap().unwrap();
    let c_club = user_commit(&src, &set, "club", "club mix");
    state.lock().unwrap().sync_from_repo(&src);
    let new_branch_res = pull(
        &clean_repo,
        &remote,
        &PullOptions {
            branch: Some("club".into()),
            ..opts.clone()
        },
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        new_branch_res.outcomes,
        vec![PullOutcome::Created {
            set_id: set.clone(),
            branch: "club".into(),
            file: clean_repo.root().join("Song @club.tset"),
            commit: c_club,
        }]
    );
    assert_eq!(clean_repo.read_ref(&set, "club").unwrap(), Some(c_club));
}

#[test]
fn restore_into_clones_untracked_repo_and_checks_out_restore_branch() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "v1-old"));
    let set = set_id(&src);
    let c1 = user_commit(&src, &set, "main", "v1");
    save_main(&src, &xml(1, 2, "v2-tip"));
    let _c2 = user_commit(&src, &set, "main", "v2");

    let hub_state = MockHubState::from_repo(&src, "Synthwave");
    let c1_hub_id = hub_state.commit_id_for_hash(&c1);
    let server = start_hub(Arc::new(Mutex::new(hub_state)));
    let remote = remote_to(&server);

    // Restore historical commit c1 into a brand-new folder.
    let parent = tempfile::tempdir().unwrap();
    let dest = default_clone_dir(parent.path(), "Synthwave");
    let mut progress_steps = Vec::new();
    let restored = restore_into(
        &dest,
        &TEST_DAW,
        &remote,
        c1_hub_id,
        Some("from-v1"),
        &mut |step| progress_steps.push(step),
    )
    .unwrap();

    assert_eq!(restored.set_id, set);
    assert_eq!(restored.branch, "from-v1");
    assert_eq!(restored.commit, c1);
    assert!(restored.file.exists());
    assert_eq!(
        fs::read(&restored.file).unwrap(),
        [MARKER, xml(1, 2, "v1-old").as_bytes()].concat()
    );
    assert!(progress_steps.contains(&Progress::Writing));

    let opened = Repo::open(&dest, &registry()).unwrap();
    assert_eq!(
        opened.remote_binding().unwrap(),
        Some(RemoteBinding {
            instance: server.url.clone(),
            repo: REPO_ID,
        })
    );
    assert_eq!(opened.read_ref(&set, "from-v1").unwrap(), Some(c1));

    // Refuses non-empty destination cleanly.
    assert!(matches!(
        restore_into(&dest, &TEST_DAW, &remote, c1_hub_id, None, &mut |_| {}),
        Err(RestoreError::DestinationExists(_))
    ));
}

#[test]
fn hub_client_wire_contracts_and_r1_helpers_match_frozen_spec() {
    let server = MockServer::route(|req| {
        match (req.method.as_str(), req.path_only()) {
        ("GET", "/api/dit/v1/repos/7") => Reply::json(
            200,
            json!({
                "id": 7,
                "projectId": 42,
                "name": "Album Repo",
                "pushSamples": true,
                "pushSamplesForced": false,
                "sets": [{
                    "ditSetId": "abc123",
                    "sessionId": 55,
                    "sessionName": "Track One",
                    "relativePath": "Sub/Track One.als",
                    "currentBranch": "club mix",
                    "branches": [{
                        "name": "club mix",
                        "headCommitHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "saveHash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "tip": {
                            "commitId": 9,
                            "message": "louder bass",
                            "committedAt": "2026-11-29T01:02:03.000Z"
                        }
                    }]
                }]
            })
            .to_string(),
        ),
        ("GET", "/api/dit/v1/commits/9") => Reply::json(
            200,
            json!({
                "id": 9,
                "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "parentHash": null,
                "saveHash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "message": "louder bass",
                "kind": "user",
                "committedAt": "2026-11-29T01:02:03.000Z",
                "branch": "club mix",
                "ditSetId": "abc123",
                "repoId": 7,
                "repoName": "Album Repo",
                "projectId": 42,
                "sessionId": 55,
                "sessionName": "Track One"
            })
            .to_string(),
        ),
        ("GET", "/api/dit/v1/repos/7/sets/abc123/commits") => Reply::json(
            200,
            json!([{
                "id": 9,
                "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "parentHash": null,
                "saveHash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "branch": "club mix",
                "message": "louder bass",
                "kind": "user",
                "committedAt": "2026-11-29T01:02:03.000Z",
                "author": "Ada"
            }])
            .to_string(),
        ),
        ("PATCH", "/api/dit/v1/repos/7/sets/abc123/branches/club%20mix") => {
            let body = req.json();
            Reply::json(
                200,
                json!({
                    "id": 12,
                    "name": body["name"],
                    "headCommitHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                })
                .to_string(),
            )
        }
        ("DELETE", "/api/dit/v1/repos/7/sets/abc123/branches/club%20mix") => {
            Reply::bytes(204, Vec::new())
        }
        ("POST", "/api/dit/v1/repos/7/sets/abc123/rename") => {
            let body = req.json();
            Reply::json(
                200,
                json!({
                    "sessionId": 55,
                    "ditSetId": "abc123",
                    "name": "New Name",
                    "localFilepath": body["localFilepath"],
                })
                .to_string(),
            )
        }
        ("GET", "/api/me/projects") => Reply::json(
            200,
            json!([
                {"id": 42, "name": "Debut LP"},
                {"id": 99, "name": "Remixes"}
            ])
            .to_string(),
        ),
        ("POST", "/api/projects/42/repos") => Reply::json(201, json!({"id": 7}).to_string()),
        ("GET", "/api/projects/42/tracks/summary") => Reply::json(
            200,
            json!([
                {"id": 201, "title": "Midnight Drive", "archivedAt": null},
                {"id": 202, "title": "Old Draft", "archivedAt": "2026-01-01T00:00:00.000Z"}
            ])
            .to_string(),
        ),
        ("POST", "/api/tracks") => Reply::json(201, json!({"id": 203}).to_string()),
        ("PATCH", "/api/sessions/55") => Reply::json(200, json!({"id": 55}).to_string()),
        _ => Reply::json(404, json!({"error": req.path}).to_string()),
    }
    });

    let remote = remote_to(&server);

    // GET /repos/:id
    let r = get_repo(&remote, 7).unwrap();
    assert_eq!(r.id, 7);
    assert_eq!(r.project_id, 42);
    assert_eq!(r.name, "Album Repo");
    assert_eq!(
        r.sets[0].relative_path.as_deref(),
        Some("Sub/Track One.als")
    );
    assert_eq!(r.sets[0].current_branch.as_deref(), Some("club mix"));
    assert_eq!(r.sets[0].branches[0].name, "club mix");
    assert_eq!(r.sets[0].branches[0].tip.as_ref().unwrap().commit_id, 9);

    // GET /commits/:id
    let c = get_commit(&remote, 9).unwrap();
    assert_eq!(c.repo_name, "Album Repo");
    assert_eq!(c.project_id, 42);

    // PATCH branch rename (URL-encoded branch with space)
    let renamed_b = rename_branch(&remote, 7, "abc123", "club mix", "radio-edit").unwrap();
    assert_eq!(renamed_b.name, "radio-edit");

    // DELETE branch (204 empty)
    delete_branch(&remote, 7, "abc123", "club mix").unwrap();

    // POST set rename
    let renamed_s = rename_set(
        &remote,
        7,
        "abc123",
        "New Name.als",
        Some("/music/New Name.als"),
    )
    .unwrap();
    assert_eq!(renamed_s.session_id, 55);
    assert_eq!(renamed_s.name, "New Name");
    assert_eq!(
        renamed_s.local_filepath.as_deref(),
        Some("/music/New Name.als")
    );
}

#[test]
fn clone_paginates_session_commits_using_tail_row_id_when_ids_are_out_of_order() {
    let (_src_root, src) = repo();
    let s1 = save_main(&src, &xml(1, 2, "v1"));
    let set = set_id(&src);
    let c1 = user_commit(&src, &set, "main", "c1");
    let s2 = save_main(&src, &xml(1, 2, "v2"));
    let c2 = user_commit(&src, &set, "main", "c2");
    let s3 = save_main(&src, &xml(1, 2, "v3"));
    let c3 = user_commit(&src, &set, "main", "c3");

    // Build a 500-row first page ordered by (committedAt DESC, id DESC) where
    // the tail row (c2) was pushed later and therefore has a higher `id` (900)
    // than earlier rows in the page (ids 10..507). Keyset pagination MUST pass
    // `before=900` (the tail row's id), NOT `before=10` (min id).
    let mut page1 = Vec::with_capacity(500);
    page1.push(json!({
        "id": 500,
        "hash": c3.to_string(),
        "parentHash": c2.to_string(),
        "saveHash": s3.to_string(),
        "branch": "main",
        "message": "c3",
        "kind": "user",
        "committedAt": "2026-11-29T03:00:00.000Z",
        "author": "Ada",
    }));
    for idx in 0..498i64 {
        page1.push(json!({
            "id": 10 + idx,
            "hash": format!("{:064x}", 1000 + idx),
            "parentHash": null,
            "saveHash": null,
            "branch": "other",
            "message": "other branch",
            "kind": "user",
            "committedAt": "2026-11-29T02:00:00.000Z",
            "author": "Ada",
        }));
    }
    page1.push(json!({
        "id": 900,
        "hash": c2.to_string(),
        "parentHash": c1.to_string(),
        "saveHash": s2.to_string(),
        "branch": "main",
        "message": "c2",
        "kind": "user",
        "committedAt": "2026-11-29T01:00:00.000Z",
        "author": "Ada",
    }));
    assert_eq!(page1.len(), 500);

    let page2 = vec![json!({
        "id": 50,
        "hash": c1.to_string(),
        "parentHash": null,
        "saveHash": s1.to_string(),
        "branch": "main",
        "message": "c1",
        "kind": "user",
        "committedAt": "2026-11-29T00:00:00.000Z",
        "author": "Ada",
    })];

    let store = src.store().clone();
    let set_clone = set.clone();
    let server = MockServer::route(move |req| match (req.method.as_str(), req.path_only()) {
        ("GET", "/api/dit/v1/repos/7") => Reply::json(
            200,
            json!({
                "id": REPO_ID,
                "projectId": PROJECT_ID,
                "name": "Paged Song",
                "pushSamples": false,
                "pushSamplesForced": false,
                "sets": [{
                    "ditSetId": set_clone,
                    "sessionId": 77,
                    "sessionName": "Song",
                    "relativePath": "Song.tset",
                    "currentBranch": "main",
                    "branches": [{
                        "name": "main",
                        "headCommitHash": c3.to_string(),
                        "saveHash": s3.to_string(),
                        "tip": {
                            "commitId": 500,
                            "message": "c3",
                            "committedAt": "2026-11-29T03:00:00.000Z"
                        }
                    }]
                }]
            })
            .to_string(),
        ),
        ("GET", path) if path == format!("/api/dit/v1/repos/7/sets/{set_clone}/commits") => {
            if req.path.contains("before=900") {
                Reply::json(200, json!(page2).to_string())
            } else if !req.path.contains("before=") {
                Reply::json(200, json!(page1).to_string())
            } else {
                Reply::json(
                    400,
                    json!({"error": format!("unexpected cursor in {}", req.path)}).to_string(),
                )
            }
        }
        ("POST", "/api/dit/v1/repos/7/objects/fetch") => {
            let body = req.json();
            let mut out = Vec::new();
            for h in body["hashes"].as_array().unwrap() {
                let id: ObjectId = h.as_str().unwrap().parse().unwrap();
                let (kind, _) = store.get(&id).unwrap();
                let frame = store.raw(&id).unwrap();
                out.extend_from_slice(id.as_bytes());
                out.push(kind.as_byte());
                out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
                out.extend_from_slice(&frame);
            }
            Reply::bytes(200, out)
        }
        _ => Reply::json(404, json!({"error": req.path}).to_string()),
    });

    let remote = remote_to(&server);
    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "Paged Song");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();

    // Verify all 3 commits arrived through generic object fetching without querying `/sessions`.
    let cloned = Repo::open(&target, &registry()).unwrap();
    let history = cloned.history(&set, "main").unwrap();
    assert_eq!(
        history.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![c3, c2, c1]
    );
}

fn make_merge_commit(
    repo: &Repo,
    set: &str,
    branch: &str,
    parent: ObjectId,
    merge_parent: ObjectId,
    body: &str,
) -> ObjectId {
    let merge_save = save_main(repo, &xml(1, 2, body));
    let parent_commit = repo.read_commit(&parent).unwrap();
    let merge_commit = crate::Commit {
        set_id: set.to_string(),
        branch: branch.to_string(),
        save: merge_save,
        parent: Some(parent),
        merge_parent: Some(merge_parent),
        message: "Merge feature into main".into(),
        author: "Ada".into(),
        kind: crate::CommitKind::User,
        at: parent_commit.at + 10,
    };
    let merge_id = repo
        .store()
        .put(
            crate::store::ObjectKind::Commit,
            &serde_json::to_vec(&merge_commit).unwrap(),
        )
        .unwrap();
    repo.write_ref(set, branch, &merge_id).unwrap();
    merge_id
}

#[test]
fn clone_and_restore_fetch_merge_parent_chains_when_source_branch_deleted() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "base"));
    let set = set_id(&src);
    let base = user_commit(&src, &set, "main", "base");

    // Diverge a feature branch with two commits.
    let feat_file = src.checkout_new_branch(&base, "feature").unwrap();
    write_set(&feat_file, &xml(1, 2, "feat1"));
    src.record_save(&feat_file).unwrap().unwrap();
    let feat1 = user_commit(&src, &set, "feature", "feat1");
    write_set(&feat_file, &xml(1, 2, "feat2"));
    src.record_save(&feat_file).unwrap().unwrap();
    let feat2 = user_commit(&src, &set, "feature", "feat2");

    // Advance main, merge feature (2-parent commit), then delete feature branch.
    save_main(&src, &xml(1, 2, "main1"));
    let main1 = user_commit(&src, &set, "main", "main1");
    let merged_id = make_merge_commit(&src, &set, "main", main1, feat2, "merged");
    src.delete_branch(&set, "feature", true, |_| false).unwrap();

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "Merge Song")));
    let server = start_hub(state.clone());
    let remote = remote_to(&server);

    // 1. Clone: must bring over feat1, feat2, and their saves even though feature branch is gone.
    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "Merge Song");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();

    let cloned = Repo::open(&target, &registry()).unwrap();
    let dag = cloned.history_dag(&set, "main").unwrap();
    let dag_ids: HashSet<ObjectId> = dag.iter().map(|e| e.id).collect();
    assert!(dag_ids.contains(&merged_id));
    assert!(dag_ids.contains(&main1));
    assert!(dag_ids.contains(&feat2));
    assert!(dag_ids.contains(&feat1));
    assert!(dag_ids.contains(&base));
    assert_eq!(cloned.find_lca(&merged_id, &feat2).unwrap(), feat2);
    assert_eq!(cloned.find_lca(&main1, &feat2).unwrap(), base);

    // 2. Restore of the merge commit into a second fresh destination also brings both parent chains.
    let merge_hub_id = state
        .lock()
        .unwrap()
        .commit_records
        .values()
        .find(|rec| rec["hash"] == merged_id.to_string())
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let dst2 = tempfile::tempdir().unwrap();
    let target2 = dst2.path().join("Restored");
    let restored = restore_into(
        &target2,
        &TEST_DAW,
        &remote,
        merge_hub_id,
        Some("restored"),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(restored.commit, merged_id);
    let restored_repo = Repo::open(&target2, &registry()).unwrap();
    let restored_dag = restored_repo.history_dag(&set, "restored").unwrap();
    let restored_ids: HashSet<ObjectId> = restored_dag.iter().map(|e| e.id).collect();
    assert!(restored_ids.contains(&feat1));
    assert!(restored_ids.contains(&feat2));
}

#[test]
fn pull_fast_forwards_when_local_head_is_ancestor_via_merge_parent() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "base"));
    let set = set_id(&src);
    let base = user_commit(&src, &set, "main", "base");

    // Create feature commit `feat` off base.
    let feat_file = src.checkout_new_branch(&base, "feature").unwrap();
    write_set(&feat_file, &xml(1, 2, "feat"));
    src.record_save(&feat_file).unwrap().unwrap();
    let feat = user_commit(&src, &set, "feature", "feat");

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "Pull Merge")));
    let server = start_hub(state.clone());
    let remote = remote_to(&server);

    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "Pull Merge");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();

    // On local clone, fast-forward main to `feat` so local main == `feat`.
    let local = Repo::open(&target, &registry()).unwrap();
    match local
        .merge(&set, "main", "feature", "me", |_| false)
        .unwrap()
    {
        crate::MergeResult::FastForward { head } => assert_eq!(head, feat),
        other => panic!("expected FastForward, got {other:?}"),
    }

    // Upstream: advance main to main1, then merge feature -> merge_commit(parent=main1, merge_parent=feat).
    save_main(&src, &xml(1, 2, "main1"));
    let main1 = user_commit(&src, &set, "main", "main1");
    let merge_commit = make_merge_commit(&src, &set, "main", main1, feat, "merged");
    state.lock().unwrap().sync_from_repo(&src);

    // Local main is `feat`, which is an ancestor of `merge_commit` ONLY via `merge_parent`.
    // Pull must recognize it as a FastForward, NOT Diverged!
    let report = pull(
        &local,
        &remote,
        &PullOptions::default(),
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    let main_outcome = report
        .outcomes
        .iter()
        .find(|o| matches!(o, PullOutcome::FastForwarded { branch, .. } if branch == "main"));
    assert!(
        main_outcome.is_some(),
        "expected FastForwarded on main, got {:?}",
        report.outcomes
    );
    assert_eq!(local.read_ref(&set, "main").unwrap(), Some(merge_commit));
    assert!(local.read_commit(&main1).is_ok());
}

#[test]
fn clone_paginates_until_merge_parent_chain_is_resolved() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "base"));
    let set = set_id(&src);
    let base = user_commit(&src, &set, "main", "base");

    let feat_file = src.checkout_new_branch(&base, "feature").unwrap();
    write_set(&feat_file, &xml(1, 2, "feat1"));
    src.record_save(&feat_file).unwrap().unwrap();
    let feat1 = user_commit(&src, &set, "feature", "feat1");
    write_set(&feat_file, &xml(1, 2, "feat2"));
    src.record_save(&feat_file).unwrap().unwrap();
    let feat2 = user_commit(&src, &set, "feature", "feat2");

    save_main(&src, &xml(1, 2, "main1"));
    let main1 = user_commit(&src, &set, "main", "main1");
    let merged = make_merge_commit(&src, &set, "main", main1, feat2, "merged");

    let s_base = src.read_commit(&base).unwrap().save;
    let s_feat1 = src.read_commit(&feat1).unwrap().save;
    let s_feat2 = src.read_commit(&feat2).unwrap().save;
    let s_main1 = src.read_commit(&main1).unwrap().save;
    let s_merged = src.read_commit(&merged).unwrap().save;

    // Page 1 has 500 rows: `merged`, `main1`, `base` (so first-parent chain is fully resolved
    // on page 1!), plus `feat2` whose parent `feat1` sits on page 2.
    let mut page1 = vec![
        json!({
            "id": 1500, "hash": merged.to_string(),
            "parentHash": main1.to_string(), "mergeParentHash": feat2.to_string(),
            "saveHash": s_merged.to_string(), "branch": "main",
            "message": "merge", "kind": "user", "committedAt": "2026-11-29T05:00:00.000Z"
        }),
        json!({
            "id": 1499, "hash": main1.to_string(),
            "parentHash": base.to_string(),
            "saveHash": s_main1.to_string(), "branch": "main",
            "message": "main1", "kind": "user", "committedAt": "2026-11-29T04:00:00.000Z"
        }),
        json!({
            "id": 1498, "hash": base.to_string(),
            "parentHash": Value::Null,
            "saveHash": s_base.to_string(), "branch": "main",
            "message": "base", "kind": "user", "committedAt": "2026-11-29T01:00:00.000Z"
        }),
        json!({
            "id": 1497, "hash": feat2.to_string(),
            "parentHash": feat1.to_string(),
            "saveHash": s_feat2.to_string(), "branch": "feature",
            "message": "feat2", "kind": "user", "committedAt": "2026-11-29T03:00:00.000Z"
        }),
    ];
    for filler_id in (1001..=1496).rev() {
        page1.push(json!({
            "id": filler_id, "hash": format!("{filler_id:064x}"),
            "parentHash": Value::Null, "saveHash": Value::Null, "branch": "other",
            "message": "filler", "kind": "user", "committedAt": "2026-11-29T00:00:00.000Z"
        }));
    }
    assert_eq!(page1.len(), 500);
    let page2 = vec![json!({
        "id": 900, "hash": feat1.to_string(),
        "parentHash": base.to_string(),
        "saveHash": s_feat1.to_string(), "branch": "feature",
        "message": "feat1", "kind": "user", "committedAt": "2026-11-29T02:00:00.000Z"
    })];

    let store = src.store().clone();
    let set_clone = set.clone();
    let server = MockServer::route(move |req| {
        match (req.method.as_str(), req.path_only()) {
        ("GET", "/api/dit/v1/repos/7") => Reply::json(
            200,
            json!({
                "id": REPO_ID, "projectId": PROJECT_ID, "name": "Paged Merge",
                "pushSamples": false, "pushSamplesForced": false,
                "sets": [{
                    "ditSetId": set_clone, "sessionId": 78, "sessionName": "Song",
                    "relativePath": "Song.tset", "currentBranch": "main",
                    "branches": [{
                        "name": "main", "headCommitHash": merged.to_string(),
                        "saveHash": s_merged.to_string(),
                        "tip": { "commitId": 1500, "message": "merge", "committedAt": "2026-11-29T05:00:00.000Z" }
                    }]
                }]
            })
            .to_string(),
        ),
        ("GET", path) if path.starts_with("/api/dit/v1/repos/7/sets/") && path.ends_with("/commits") => {
            if req.path.contains("before=1001") {
                Reply::json(200, json!(page2).to_string())
            } else if !req.path.contains("before=") {
                Reply::json(200, json!(page1).to_string())
            } else {
                Reply::json(400, json!({"error": req.path}).to_string())
            }
        }
        ("POST", "/api/dit/v1/repos/7/objects/fetch") => {
            let body = req.json();
            let mut out = Vec::new();
            for h in body["hashes"].as_array().unwrap() {
                let id: ObjectId = h.as_str().unwrap().parse().unwrap();
                let (kind, _) = store.get(&id).unwrap();
                let frame = store.raw(&id).unwrap();
                out.extend_from_slice(id.as_bytes());
                out.push(kind.as_byte());
                out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
                out.extend_from_slice(&frame);
            }
            Reply::bytes(200, out)
        }
        _ => Reply::json(404, json!({"error": req.path}).to_string()),
    }
    });

    let remote = remote_to(&server);
    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "Paged Merge");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();

    // Verify merge-parent history arrived via generic object fetching without querying `/sessions`.
    let cloned = Repo::open(&target, &registry()).unwrap();
    let dag = cloned.history_dag(&set, "main").unwrap();
    assert!(dag.iter().any(|e| e.id == feat1));
}

#[test]
fn pull_and_restore_fail_while_merge_or_rebase_is_in_progress() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "v1"));
    let set = set_id(&src);
    let _c1 = user_commit(&src, &set, "main", "v1");

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "Guarded")));
    let server = start_hub(state.clone());
    let remote = remote_to(&server);

    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "Guarded");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();
    let local = Repo::open(&target, &registry()).unwrap();
    let commit_hub_id = *state.lock().unwrap().commit_records.keys().next().unwrap();

    // Simulate paused MERGE_STATE.
    let merge_state = local.root().join(".dit/MERGE_STATE");
    fs::write(&merge_state, "{}").unwrap();
    assert!(matches!(
        pull(
            &local,
            &remote,
            &PullOptions::default(),
            |_| false,
            &mut |_| {}
        )
        .unwrap_err(),
        SyncError::Repo(crate::RepoError::MergeInProgress)
    ));
    assert!(matches!(
        super::restore::restore(
            &[local.root().to_path_buf()],
            &registry(),
            &remote,
            commit_hub_id,
            Some("r1"),
            &mut |_| {},
        )
        .unwrap_err(),
        RestoreError::Repo(crate::RepoError::MergeInProgress)
    ));
    fs::remove_file(&merge_state).unwrap();

    // Simulate paused REBASE_STATE.
    let rebase_state = local.root().join(".dit/REBASE_STATE");
    fs::write(&rebase_state, "{}").unwrap();
    assert!(matches!(
        pull(
            &local,
            &remote,
            &PullOptions::default(),
            |_| false,
            &mut |_| {}
        )
        .unwrap_err(),
        SyncError::Repo(crate::RepoError::RebaseInProgress)
    ));
    assert!(matches!(
        super::restore::restore(
            &[local.root().to_path_buf()],
            &registry(),
            &remote,
            commit_hub_id,
            Some("r2"),
            &mut |_| {},
        )
        .unwrap_err(),
        RestoreError::Repo(crate::RepoError::RebaseInProgress)
    ));
}

#[test]
fn pull_streams_chunked_samples_and_refuses_symlinked_samples_escape() {
    let (_src_root, src) = repo();
    let samples_dir = src.root().join("Samples/Imported");
    fs::create_dir_all(&samples_dir).unwrap();
    // > 300 KiB payload so Store::put_leaf splits it into multiple CDC chunks.
    let big_sample: Vec<u8> = (0usize..(320 * 1024))
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xff) as u8)
        .collect();
    fs::write(samples_dir.join("stem.wav"), &big_sample).unwrap();

    let doc = format!(
        "{}\n<sample kind=\"project\" path=\"stem.wav\" rel=\"Samples/Imported/stem.wav\"/>",
        xml(1, 2, "v1")
    );
    save_main(&src, &doc);
    let set = set_id(&src);
    let _c1 = user_commit(&src, &set, "main", "with big stem");

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "Big Stems")));
    let server = start_hub(state);
    let remote = remote_to(&server);

    // 1. Clone streams the multi-chunk sample byte-for-byte.
    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "Big Stems");
    let cloned = clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();
    assert_eq!(cloned.samples_materialized, 1);
    assert_eq!(
        fs::read(target.join("Samples/Imported/stem.wav")).unwrap(),
        big_sample
    );

    // 2. If `Samples/` is replaced by a symlink/junction pointing outside the repo,
    // pull must NOT write sample bytes through it into the outside folder.
    let outside = dst.path().join("Outside");
    fs::create_dir_all(&outside).unwrap();
    fs::remove_dir_all(target.join("Samples")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, target.join("Samples")).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(target.join("Samples"))
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let local = Repo::open(&target, &registry()).unwrap();
    let pulled = pull(
        &local,
        &remote,
        &PullOptions::default(),
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(pulled.samples_materialized, 0);
    assert!(
        !outside.join("Imported/stem.wav").exists(),
        "materialize_samples must never write outside repo root via symlinked Samples/"
    );
}

#[test]
fn clone_and_pull_preserve_samples_watermark_when_push_samples_is_off() {
    let (_src_root, src) = repo();
    let samples_dir = src.root().join("Samples/Imported");
    fs::create_dir_all(&samples_dir).unwrap();
    fs::write(samples_dir.join("kick.wav"), b"RIFF-KICK").unwrap();

    let doc_v1 = format!(
        "{}\n<sample kind=\"project\" path=\"kick.wav\" rel=\"Samples/Imported/kick.wav\"/>",
        xml(1, 2, "v1")
    );
    save_main(&src, &doc_v1);
    let set = set_id(&src);
    let _c1 = user_commit(&src, &set, "main", "v1");

    let mut hub_state = MockHubState::from_repo(&src, "No Samples Yet");
    hub_state.push_samples = false;
    let state = Arc::new(Mutex::new(hub_state));
    let server = start_hub(state.clone());
    let remote = remote_to(&server);

    // 1. Clone with push_samples=false leaves PushedBranch.samples as None.
    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "No Samples Yet");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();
    let local = Repo::open(&target, &registry()).unwrap();
    assert_eq!(
        local.pushed(&set).unwrap().unwrap().branches["main"].samples,
        None
    );

    // 2. Pull with push_samples=false still keeps PushedBranch.samples as None.
    let doc_v2 = format!(
        "{}\n<sample kind=\"project\" path=\"kick.wav\" rel=\"Samples/Imported/kick.wav\"/>",
        xml(1, 2, "v2")
    );
    save_main(&src, &doc_v2);
    let c2 = user_commit(&src, &set, "main", "v2");
    {
        let mut s = state.lock().unwrap();
        let mut updated = MockHubState::from_repo(&src, "No Samples Yet");
        updated.push_samples = false;
        *s = updated;
    }
    let pulled = pull(
        &local,
        &remote,
        &PullOptions::default(),
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert!(matches!(
        pulled.outcomes.as_slice(),
        [PullOutcome::FastForwarded { to, .. }] if *to == c2
    ));
    assert_eq!(
        local.pushed(&set).unwrap().unwrap().branches["main"].samples,
        None
    );

    // 3. Once hub enables push_samples=true and has the sample, a subsequent pull
    //    advances PushedBranch.samples to the new head.
    let doc_v3 = format!(
        "{}\n<sample kind=\"project\" path=\"kick.wav\" rel=\"Samples/Imported/kick.wav\"/>",
        xml(1, 2, "v3")
    );
    save_main(&src, &doc_v3);
    let c3 = user_commit(&src, &set, "main", "v3");
    {
        let mut s = state.lock().unwrap();
        let mut updated = MockHubState::from_repo(&src, "No Samples Yet");
        updated.push_samples = true;
        *s = updated;
    }
    let pulled = pull(
        &local,
        &remote,
        &PullOptions::default(),
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert!(matches!(
        pulled.outcomes.as_slice(),
        [PullOutcome::FastForwarded { to, .. }] if *to == c3
    ));
    assert_eq!(
        local.pushed(&set).unwrap().unwrap().branches["main"].samples,
        Some(c3)
    );
    assert!(pending(&local, None).unwrap().is_empty());
}

#[test]
fn pull_fast_forwards_cleanly_over_view_only_working_save() {
    let (_src_root, src) = repo();
    save_main(&src, &xml(1, 2, "v1"));
    let set = set_id(&src);
    let _c1 = user_commit(&src, &set, "main", "v1");

    let state = Arc::new(Mutex::new(MockHubState::from_repo(&src, "View Only")));
    let server = start_hub(state.clone());
    let remote = remote_to(&server);

    let dst = tempfile::tempdir().unwrap();
    let target = default_clone_dir(dst.path(), "View Only");
    clone(&remote, REPO_ID, &target, &TEST_DAW, &mut |_| {}).unwrap();
    let local = Repo::open(&target, &registry()).unwrap();

    // Write a view-only change (different masked ids -> different xml_hash, identical masked tree)
    // and record it as a save so working_changed is false.
    let main_file = target.join("Song.tset");
    write_set(&main_file, &xml(99, 88, "v1"));
    local.record_save(&main_file).unwrap().unwrap();
    assert!(!local.working_changed(&set, "main").unwrap());

    // Advance upstream and pull: must fast-forward cleanly instead of writing a @hub-<date> sibling.
    save_main(&src, &xml(1, 2, "v2"));
    let c2 = user_commit(&src, &set, "main", "v2");
    *state.lock().unwrap() = MockHubState::from_repo(&src, "View Only");

    let report = pull(
        &local,
        &remote,
        &PullOptions::default(),
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert!(matches!(
        report.outcomes.as_slice(),
        [PullOutcome::FastForwarded { to, .. }] if *to == c2
    ));
    assert_eq!(local.read_ref(&set, "main").unwrap(), Some(c2));
}
