//! Integration tests for `commit --rename-of`, `log --branch`, and Epic 6 CLI commands
//! (`branch`, `checkout <branch>`, `clone`, `fetch`, `pull`, `remote` / `remote -v`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clap::Parser;
use dit_cli::{Cli, Context, Env, IsOpenFn, OpenInDawFn, RemoteSource};
use dit_core::remote::test_support::{MockServer, Recorded, Reply, remote_to};
use dit_core::remote::{Remote, RemoteError, TokenStore};
use dit_core::repo::{PushedSet, RemoteBinding};
use dit_core::{CommitKind, Daw, ObjectId, ObjectRead, Repo, Store};
use dit_daw_ableton::Ableton;
use dit_daws::registry;
use dit_ipc::Run;
use serde_json::{Value, json};
use tempfile::TempDir;

const PROJECT: &str = "Contract Fixtures Project";
const EMPTY: &str = "Empty Set.als";
const REPO_ID: i64 = 7;
const PROJECT_ID: i64 = 42;

fn copy_fixture_project(root: &Path, name: &str, files: &[&str]) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dit-daw-ableton/fixtures")
        .join(PROJECT);
    for file in files {
        fs::copy(source.join(file), dir.join(file)).unwrap();
    }
    dir
}

fn set_tempo(path: &Path, bpm: &str) {
    let xml = String::from_utf8(Ableton.decode(&fs::read(path).unwrap()).unwrap()).unwrap();
    let tempo = xml.find("<Tempo>").expect("set has tempo");
    let value = tempo + xml[tempo..].find("<Manual Value=\"").unwrap() + "<Manual Value=\"".len();
    let end = value + xml[value..].find('"').unwrap();
    let edited = format!("{}{bpm}{}", &xml[..value], &xml[end..]);
    fs::write(path, Ableton.encode(edited.as_bytes()).unwrap()).unwrap();
}

fn read_tempo(path: &Path) -> String {
    let xml = String::from_utf8(Ableton.decode(&fs::read(path).unwrap()).unwrap()).unwrap();
    let tempo = xml.find("<Tempo>").expect("set has tempo");
    let value = tempo + xml[tempo..].find("<Manual Value=\"").unwrap() + "<Manual Value=\"".len();
    let end = value + xml[value..].find('"').unwrap();
    xml[value..end].to_string()
}

struct MockSource {
    _dir: TempDir,
    config: PathBuf,
    server: MockServer,
}

impl MockSource {
    fn new(server: MockServer) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("dit").join("config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        MockSource {
            _dir: dir,
            config,
            server,
        }
    }

    fn url(&self) -> String {
        self.server.url.clone()
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> (dit_ipc::Done, String) {
        let run = Run {
            cwd: cwd.to_path_buf(),
            env: Env {
                author: Some("tester".to_string()),
                user: Some("tester".to_string()),
                machine: Some("studio-mac".to_string()),
            },
            argv: args.iter().map(|s| s.to_string()).collect(),
        };
        let mut stderr = Vec::new();
        let done = dit_cli::handle(run, &mut stderr, self);
        (done, String::from_utf8(stderr).unwrap())
    }

    fn json(&self, cwd: &Path, args: &[&str]) -> Value {
        let mut all = args.to_vec();
        all.push("--json");
        let (done, stderr) = self.run(cwd, &all);
        assert_eq!(
            done.code, 0,
            "dit {all:?} failed: {:?} (stderr: {stderr})",
            done.refusal
        );
        serde_json::from_str(&done.stdout).expect("valid JSON output")
    }

    fn run_with_hooks<'a>(
        &self,
        cwd: &Path,
        args: &[&str],
        is_open: Option<&'a IsOpenFn<'a>>,
        open_in_daw: Option<&'a OpenInDawFn<'a>>,
    ) -> Result<(dit_cli::Done, String), String> {
        let argv = std::iter::once("dit").chain(args.iter().copied());
        let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
        let mut stderr = Vec::new();
        let mut cx = Context::new(
            Env {
                author: Some("tester".to_string()),
                user: Some("tester".to_string()),
                machine: Some("studio-mac".to_string()),
            },
            &mut stderr,
            self,
        );
        cx.is_open = is_open;
        cx.open_in_daw = open_in_daw;
        let result = dit_cli::run(cli, cwd, &mut cx);
        let err_text = String::from_utf8(stderr).unwrap();
        result
            .map(|done| (done, err_text))
            .map_err(|e| e.to_string())
    }
}

impl RemoteSource for MockSource {
    fn config_path(&self) -> Result<PathBuf, RemoteError> {
        Ok(self.config.clone())
    }

    fn tokens(&self) -> Result<Box<dyn TokenStore>, RemoteError> {
        Err(RemoteError::NoKeyring)
    }

    fn open(&self) -> Result<Remote, RemoteError> {
        Ok(remote_to(&self.server))
    }
}

/// Shared mock hub state that mirrors a live `Repo` (for clone, fetch, pull tests).
struct SyncHubState {
    repo_name: String,
    sets: Vec<Value>,
    stores: Vec<Store>,
}

impl SyncHubState {
    fn from_repo(repo: &Repo, repo_name: &str) -> Self {
        let mut state = SyncHubState {
            repo_name: repo_name.to_string(),
            sets: Vec::new(),
            stores: vec![repo.store().clone()],
        };
        state.sync_from_repo(repo);
        state
    }

    fn sync_from_repo(&mut self, repo: &Repo) {
        self.stores.push(repo.store().clone());
        self.sets.clear();
        for (sid, (set_id, main_rel)) in (100i64..).zip(repo.sets().unwrap()) {
            let session_name = Path::new(&main_rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Set")
                .to_string();
            let mut branches = Vec::new();
            for info in repo.list_branches(&set_id).unwrap() {
                let tip_save = info
                    .head
                    .map(|h| repo.read_commit(&h).unwrap().save)
                    .or_else(|| repo.log(&set_id, &info.name).unwrap().pop());
                branches.push(json!({
                    "name": info.name,
                    "headCommitHash": info.head.map(|h| h.to_string()),
                    "saveHash": tip_save.map(|s| s.to_string()),
                }));
            }
            self.sets.push(json!({
                "ditSetId": set_id,
                "sessionId": sid,
                "sessionName": session_name,
                "relativePath": main_rel,
                "currentBranch": "main",
                "branches": branches,
            }));
        }
    }

    fn serve(&self, req: &Recorded) -> Reply {
        let path = req.path_only();
        if path == format!("/api/dit/v1/repos/{REPO_ID}") {
            return Reply::json(
                200,
                json!({
                    "id": REPO_ID,
                    "projectId": PROJECT_ID,
                    "name": self.repo_name,
                    "sets": self.sets,
                    "pushSamples": false,
                    "pushSamplesForced": false,
                })
                .to_string(),
            );
        }
        if path == format!("/api/dit/v1/repos/{REPO_ID}/objects/fetch") {
            let body = req.json();
            let mut out = Vec::new();
            let mut missing = Vec::new();
            let mut asked = Vec::new();
            for h in body["hashes"].as_array().unwrap() {
                let id: ObjectId = h.as_str().unwrap().parse().unwrap();
                if !asked.contains(&id) {
                    asked.push(id);
                }
            }
            for id in asked {
                let found = self
                    .stores
                    .iter()
                    .rev()
                    .find_map(|s| s.get(&id).ok().map(|(kind, _)| (s, kind)));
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

// ============================================================================
// 1. RENAME-OF & LOG --BRANCH
// ============================================================================

#[test]
fn commit_with_rename_of_keeps_lineage_and_syncs_rename_to_hub() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Rename Project", &[EMPTY]);

    let rename_calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let rename_cb = rename_calls.clone();

    let server = MockServer::route(move |req| match (req.method.as_str(), req.path_only()) {
        ("GET", "/api/dit/v1/repos/7") => Reply::json(
            200,
            json!({
                "id": REPO_ID,
                "projectId": PROJECT_ID,
                "name": "Rename Project",
                "sets": [],
                "pushSamples": false,
                "pushSamplesForced": false,
            })
            .to_string(),
        ),
        ("POST", "/api/dit/v1/repos/7/sets") => {
            Reply::json(200, json!({"sessionId": 401}).to_string())
        }
        ("POST", "/api/dit/v1/repos/7/saves") => Reply::json(200, json!({"ok": true}).to_string()),
        ("POST", "/api/dit/v1/repos/7/objects/missing") => {
            Reply::json(200, json!({"missing": [], "claimed": []}).to_string())
        }
        ("POST", "/api/dit/v1/repos/7/commits") => {
            Reply::json(200, json!({"ok": true}).to_string())
        }
        ("POST", p) if p.starts_with("/api/dit/v1/repos/7/sets/") && p.ends_with("/rename") => {
            let body = req.json();
            rename_cb
                .lock()
                .unwrap()
                .push((p.to_string(), body.clone()));
            Reply::json(
                200,
                json!({
                    "sessionId": 401,
                    "ditSetId": p.trim_start_matches("/api/dit/v1/repos/7/sets/").trim_end_matches("/rename"),
                    "name": body["newFileName"],
                    "localFilepath": body["localFilepath"],
                })
                .to_string(),
            )
        }
        other => panic!("unexpected request {other:?}"),
    });
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    Repo::open(&project_dir, &registry())
        .unwrap()
        .bind_remote(&RemoteBinding {
            instance: source.url(),
            repo: REPO_ID,
        })
        .unwrap();
    let first = source.json(&project_dir, &["commit", "-m", "v1", EMPTY]);
    let repo_before = Repo::open(&project_dir, &registry()).unwrap();
    let original_set_id = repo_before.sets().unwrap().into_keys().next().unwrap();

    // Producer saves under a new file name and edits tempo.
    let renamed_file = "Empty Set v2.als";
    fs::rename(project_dir.join(EMPTY), project_dir.join(renamed_file)).unwrap();
    set_tempo(&project_dir.join(renamed_file), "130");

    let second = source.json(
        &project_dir,
        &[
            "commit",
            "-m",
            "v2 after rename",
            "--rename-of",
            EMPTY,
            renamed_file,
        ],
    );
    assert_eq!(second["renamedFrom"], EMPTY);
    assert_ne!(second["id"], first["id"]);

    // Same `set_id` and full commit history preserved!
    let repo_after = Repo::open(&project_dir, &registry()).unwrap();
    let sets_after = repo_after.sets().unwrap();
    assert_eq!(sets_after.len(), 1);
    assert_eq!(
        sets_after.get(&original_set_id).map(String::as_str),
        Some(renamed_file)
    );

    let log = source.json(&project_dir, &["log", renamed_file]);
    let commits = log["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0]["message"], "v2 after rename");
    assert_eq!(commits[1]["message"], "v1");

    // Hub received POST /repos/7/sets/:setId/rename with new file name!
    let calls = rename_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0,
        format!("/api/dit/v1/repos/7/sets/{original_set_id}/rename")
    );
    assert_eq!(calls[0].1["newFileName"], renamed_file);
}

#[test]
fn log_with_branch_flag_views_specified_branch_history() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Log Branch Project", &[EMPTY]);
    let server = MockServer::route(|req| panic!("offline test hit {}", req.path_only()));
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    let c1 = source.json(
        &project_dir,
        &["commit", "--no-push", "-m", "main-1", EMPTY],
    );
    source.json(&project_dir, &["branch", "alt"]);

    // Commit on `alt` only.
    set_tempo(&project_dir.join("Empty Set @alt.als"), "135");
    source.json(
        &project_dir,
        &["commit", "--no-push", "-m", "alt-2", "Empty Set @alt.als"],
    );

    // `dit log --branch main` shows only `main-1`.
    let main_log = source.json(&project_dir, &["log", "--branch", "main"]);
    assert_eq!(main_log["commits"].as_array().unwrap().len(), 1);
    assert_eq!(main_log["commits"][0]["id"], c1["id"]);

    // `dit log --branch alt` shows `alt-2` followed by `main-1`.
    let alt_log = source.json(&project_dir, &["log", "--branch", "alt"]);
    let alt_commits = alt_log["commits"].as_array().unwrap();
    assert_eq!(alt_commits.len(), 2);
    assert_eq!(alt_commits[0]["message"], "alt-2");
    assert_eq!(alt_commits[1]["message"], "main-1");

    // Unknown branch fails cleanly.
    let (missing, _) = source.run(&project_dir, &["log", "--branch", "nope"]);
    assert_eq!(missing.code, 1);
    assert!(
        missing
            .refusal
            .as_deref()
            .unwrap_or_default()
            .contains("nope"),
        "{:?}",
        missing.refusal
    );
}

// ============================================================================
// 2. EPIC 6 COMMANDS
// ============================================================================

#[test]
fn branch_list_create_rename_delete_with_hub_sync_and_open_guards() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Branch Project", &[EMPTY]);

    let hub_calls = Arc::new(Mutex::new(Vec::<(String, String, Option<Value>)>::new()));
    let hub_cb = hub_calls.clone();

    let server = MockServer::route(move |req| {
        let method = req.method.clone();
        let path = req.path_only().to_string();
        match (method.as_str(), path.as_str()) {
            ("PATCH", p) if p.contains("/branches/") => {
                let body = req.json();
                let new_name = body["name"].as_str().unwrap().to_string();
                hub_cb.lock().unwrap().push((method, path, Some(body)));
                Reply::json(
                    200,
                    json!({"id": 9, "name": new_name, "headCommitHash": null}).to_string(),
                )
            }
            ("DELETE", p) if p.contains("/branches/") => {
                hub_cb.lock().unwrap().push((method, path, None));
                Reply::json(204, "")
            }
            other => panic!("unexpected request {other:?}"),
        }
    });
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    source.json(&project_dir, &["commit", "--no-push", "-m", "base", EMPTY]);

    // Bind repo to mock hub so delete/rename sync to hub.
    let repo = Repo::open(&project_dir, &registry()).unwrap();
    repo.bind_remote(&RemoteBinding {
        instance: source.url(),
        repo: REPO_ID,
    })
    .unwrap();
    let set_id = repo.sets().unwrap().into_keys().next().unwrap();

    // 1. Create branch.
    let created = source.json(&project_dir, &["branch", "groove"]);
    assert_eq!(created["action"], "created");
    assert_eq!(created["branch"], "groove");
    assert_eq!(created["file"], "Empty Set @groove.als");
    assert!(project_dir.join("Empty Set @groove.als").is_file());

    // 2. List branches (JSON + text).
    let listed = source.json(&project_dir, &["branch"]);
    let branches = listed["sets"][0]["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 2);
    assert_eq!(branches[0]["name"], "main");
    assert_eq!(branches[1]["name"], "groove");

    let (list_text, _) = source.run(&project_dir, &["branch"]);
    assert_eq!(list_text.code, 0);
    assert!(list_text.stdout.contains("main"), "{}", list_text.stdout);
    assert!(list_text.stdout.contains("groove"), "{}", list_text.stdout);

    // 3. Refuse deleting/renaming `main` in any case.
    let (del_main, _) = source.run(&project_dir, &["branch", "-d", "MAIN"]);
    assert_eq!(del_main.code, 1);
    assert!(
        del_main
            .refusal
            .as_deref()
            .unwrap_or_default()
            .contains("main"),
        "{:?}",
        del_main.refusal
    );
    let (ren_main, _) = source.run(&project_dir, &["branch", "-m", "main", "other"]);
    assert_eq!(ren_main.code, 1);

    // 4. Refuse deleting or renaming when file is open in Live!
    let open_path = project_dir.join("Empty Set @groove.als");
    let open_guard = |p: &Path| p.file_name() == open_path.file_name();
    let del_open = source
        .run_with_hooks(
            &project_dir,
            &["branch", "-d", "groove"],
            Some(&open_guard),
            None,
        )
        .unwrap_err();
    assert!(del_open.contains("open in the DAW"), "{del_open}");
    let ren_open = source
        .run_with_hooks(
            &project_dir,
            &["branch", "-m", "groove", "funky"],
            Some(&open_guard),
            None,
        )
        .unwrap_err();
    assert!(ren_open.contains("open in the DAW"), "{ren_open}");
    assert!(
        hub_calls.lock().unwrap().is_empty(),
        "refused ops must not touch hub"
    );

    // 5. Rename branch when closed -> moves file & syncs PATCH to hub.
    let renamed = source.json(&project_dir, &["branch", "-m", "groove", "funky"]);
    assert_eq!(renamed["action"], "renamed");
    assert_eq!(renamed["oldName"], "groove");
    assert_eq!(renamed["newName"], "funky");
    assert_eq!(renamed["newFile"], "Empty Set @funky.als");
    assert_eq!(renamed["hubSynced"], true);
    assert!(!project_dir.join("Empty Set @groove.als").exists());
    assert!(project_dir.join("Empty Set @funky.als").is_file());

    // 6. Delete branch when closed -> removes file & syncs DELETE to hub.
    let deleted = source.json(&project_dir, &["branch", "-d", "funky"]);
    assert_eq!(deleted["action"], "deleted");
    assert_eq!(deleted["branch"], "funky");
    assert_eq!(deleted["fileRemoved"], true);
    assert_eq!(deleted["hubSynced"], true);
    assert!(!project_dir.join("Empty Set @funky.als").exists());

    let calls = hub_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "PATCH");
    assert_eq!(
        calls[0].1,
        format!("/api/dit/v1/repos/7/sets/{set_id}/branches/groove")
    );
    assert_eq!(calls[0].2.as_ref().unwrap()["name"], "funky");
    assert_eq!(calls[1].0, "DELETE");
    assert_eq!(
        calls[1].1,
        format!("/api/dit/v1/repos/7/sets/{set_id}/branches/funky")
    );
}

#[test]
fn checkout_existing_branch_opens_in_live_and_preserves_checkout_b() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Checkout Project", &[EMPTY]);
    let server = MockServer::route(|req| panic!("offline test hit {}", req.path_only()));
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    let c1 = source.json(&project_dir, &["commit", "--no-push", "-m", "first", EMPTY]);
    let cid = c1["id"].as_str().unwrap();

    // Existing `dit checkout <commit> -b <name>` behavior stays exact (no `opened` field in JSON).
    let created = source.json(&project_dir, &["checkout", &cid[..8], "-b", "alt"]);
    assert_eq!(created["file"], "Empty Set @alt.als");
    assert_eq!(created["branch"], "alt");
    assert!(created.get("opened").is_none());

    // `dit checkout <branch>` opens the branch file in Live!
    let launched = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let launched_cb = launched.clone();
    let opener = move |path: &Path| {
        launched_cb.lock().unwrap().push(path.to_path_buf());
        Ok(())
    };
    let (done, _) = source
        .run_with_hooks(
            &project_dir,
            &["checkout", "alt", "--json"],
            None,
            Some(&opener),
        )
        .unwrap();
    let parsed: Value = serde_json::from_str(&done.text).unwrap();
    assert_eq!(parsed["file"], "Empty Set @alt.als");
    assert_eq!(parsed["branch"], "alt");
    assert_eq!(parsed["opened"], true);
    assert_eq!(launched.lock().unwrap().len(), 1);
    assert_eq!(
        launched.lock().unwrap()[0].file_name().unwrap(),
        "Empty Set @alt.als"
    );

    // Text output with `--no-open` resolves cleanly without launching Live.
    let (no_open, _) = source.run(&project_dir, &["checkout", "alt", "--no-open"]);
    assert_eq!(no_open.code, 0, "{:?}", no_open.refusal);
    assert_eq!(no_open.stdout.trim(), "Empty Set @alt.als (branch alt)");
}

#[test]
fn clone_fetch_and_pull_cover_clean_dirty_and_open_in_live() {
    let root = tempfile::tempdir().unwrap();
    let src_dir = copy_fixture_project(root.path(), "Source Project", &[EMPTY]);

    // Build source repo with `main` commit + `alt` branch commit.
    let src_repo = Repo::init(&src_dir, &Ableton).unwrap();
    src_repo.record_save(&src_dir.join(EMPTY)).unwrap();
    let c1 = src_repo
        .commit(
            &src_repo.sets().unwrap().into_keys().next().unwrap(),
            "main",
            "initial",
            "producer",
            CommitKind::User,
        )
        .unwrap();
    let set_id = src_repo.sets().unwrap().into_keys().next().unwrap();
    let alt_path = src_repo.create_branch(&set_id, "alt", Some(&c1)).unwrap();
    set_tempo(&alt_path, "132");
    src_repo.record_save(&alt_path).unwrap();
    src_repo
        .commit(&set_id, "alt", "alt groove", "producer", CommitKind::User)
        .unwrap();

    let hub_state = Arc::new(Mutex::new(SyncHubState::from_repo(
        &src_repo,
        "Studio Song",
    )));
    let hub_cb = hub_state.clone();
    let server = MockServer::route(move |req| hub_cb.lock().unwrap().serve(req));
    let source = MockSource::new(server);

    // 1. `dit clone <url>` into default `<Repo Name> Project` dir.
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let clone_url = format!("{}/repos/{REPO_ID}", source.url());
    let cloned = source.json(&workspace, &["clone", &clone_url]);
    assert_eq!(cloned["repoId"], REPO_ID);
    assert_eq!(cloned["repoName"], "Studio Song");
    let cloned_dir = workspace.join("Studio Song Project");
    assert!(cloned_dir.join(EMPTY).is_file());
    assert!(cloned_dir.join("Empty Set @alt.als").is_file());
    assert_eq!(read_tempo(&cloned_dir.join("Empty Set @alt.als")), "132");

    // 2. `dit clone <numeric-id> <explicit-dir>` in text mode.
    let clone2_dir = workspace.join("Custom Clone");
    let (clone_text, _) = source.run(
        &workspace,
        &["clone", &REPO_ID.to_string(), clone2_dir.to_str().unwrap()],
    );
    assert_eq!(clone_text.code, 0, "{:?}", clone_text.refusal);
    assert!(
        clone_text.stdout.contains("Cloned Studio Song"),
        "{}",
        clone_text.stdout
    );
    assert!(clone2_dir.join(EMPTY).is_file());

    // 3. Advance `main` on source repo and sync mock hub -> `dit fetch` updates `.dit/refs/remotes/`
    //    without touching the cloned working `.als` file!
    set_tempo(&src_dir.join(EMPTY), "124");
    src_repo.record_save(&src_dir.join(EMPTY)).unwrap();
    let c2 = src_repo
        .commit(&set_id, "main", "bump to 124", "producer", CommitKind::User)
        .unwrap();
    hub_state.lock().unwrap().sync_from_repo(&src_repo);

    let before_fetch_tempo = read_tempo(&cloned_dir.join(EMPTY));
    let fetched = source.json(&cloned_dir, &["fetch"]);
    assert_eq!(fetched["updatedRefs"].as_array().unwrap().len(), 1);
    assert_eq!(fetched["updatedRefs"][0]["newCommit"], c2.to_string());
    assert_eq!(
        read_tempo(&cloned_dir.join(EMPTY)),
        before_fetch_tempo,
        "fetch must never touch working files"
    );
    let cloned_repo = Repo::open(&cloned_dir, &registry()).unwrap();
    assert_eq!(
        cloned_repo.read_remote_ref(&set_id, "main").unwrap(),
        Some(c2)
    );

    // 4. `dit pull` on a CLEAN, CLOSED branch fast-forwards in place!
    let pulled_clean = source.json(&cloned_dir, &["pull"]);
    let main_outcome = pulled_clean["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["branch"] == "main")
        .unwrap();
    assert_eq!(main_outcome["status"], "fastForwarded");
    assert_eq!(read_tempo(&cloned_dir.join(EMPTY)), "124");

    // 5. Advance `main` again to 128 -> `dit pull` while file is OPEN IN LIVE writes `@hub-<date>.als`
    //    and leaves the open working file untouched!
    set_tempo(&src_dir.join(EMPTY), "128");
    src_repo.record_save(&src_dir.join(EMPTY)).unwrap();
    src_repo
        .commit(&set_id, "main", "bump to 128", "producer", CommitKind::User)
        .unwrap();
    hub_state.lock().unwrap().sync_from_repo(&src_repo);

    let main_file_name = std::ffi::OsStr::new(EMPTY);
    let open_check = |p: &Path| p.file_name() == Some(main_file_name);
    let (open_pull, _) = source
        .run_with_hooks(&cloned_dir, &["pull", "--json"], Some(&open_check), None)
        .unwrap();
    let open_json: Value = serde_json::from_str(&open_pull.text).unwrap();
    let open_outcome = open_json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["branch"] == "main")
        .unwrap();
    assert_eq!(open_outcome["status"], "siblingWritten");
    assert_eq!(open_outcome["reason"], "openInDaw");
    let sibling_path = PathBuf::from(open_outcome["sibling"].as_str().unwrap());
    assert!(sibling_path.is_file());
    assert!(
        sibling_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("@hub-"),
        "{}",
        sibling_path.display()
    );
    assert_eq!(read_tempo(&sibling_path), "128");
    assert_eq!(
        read_tempo(&cloned_dir.join(EMPTY)),
        "124",
        "open working file must never be overwritten"
    );

    // 6. On `clone2_dir`, make DIRTY local edits -> `dit pull` preserves local edits and writes `@hub-<date>.als`!
    set_tempo(&clone2_dir.join(EMPTY), "99");
    let (dirty_pull, _) = source.run(&clone2_dir, &["pull"]);
    assert_eq!(dirty_pull.code, 0, "{:?}", dirty_pull.refusal);
    assert!(
        dirty_pull
            .stdout
            .contains("preserved local file (local edits)"),
        "{}",
        dirty_pull.stdout
    );
    assert!(dirty_pull.stdout.contains("@hub-"), "{}", dirty_pull.stdout);
    assert_eq!(
        read_tempo(&clone2_dir.join(EMPTY)),
        "99",
        "dirty working file must never be overwritten"
    );
}

#[test]
fn remote_shows_unbound_bound_verbose_and_rebinds_with_set() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Remote Project", &[EMPTY]);

    let server = MockServer::route(move |req| match (req.method.as_str(), req.path_only()) {
        ("GET", "/api/dit/v1/repos/7") => Reply::json(
            200,
            json!({
                "id": REPO_ID,
                "projectId": PROJECT_ID,
                "name": "Remote Project",
                "sets": [],
                "pushSamples": false,
                "pushSamplesForced": false,
            })
            .to_string(),
        ),
        other => panic!("unexpected request {other:?}"),
    });
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);

    // 1. Unbound: offline text + JSON.
    let (unbound_text, _) = source.run(&project_dir, &["remote"]);
    assert_eq!(unbound_text.code, 0);
    assert_eq!(
        unbound_text.stdout.trim(),
        "No remote configured. Run dit remote add <path> or bind this repo with a hub integration."
    );
    let unbound_json = source.json(&project_dir, &["remote"]);
    assert_eq!(unbound_json["bound"], false);

    // 2. Bind to an old instance URL.
    let repo = Repo::open(&project_dir, &registry()).unwrap();
    repo.bind_remote(&RemoteBinding {
        instance: "https://old.example.com".to_string(),
        repo: REPO_ID,
    })
    .unwrap();
    let set_id = repo.sets().unwrap().into_keys().next().unwrap();
    // Write no pushed sets yet so `rebind` succeeds cleanly against empty `sets: []`.
    let _ = (set_id, PushedSet::default());

    let (bound_text, _) = source.run(&project_dir, &["remote"]);
    assert_eq!(bound_text.code, 0);
    assert_eq!(bound_text.stdout.trim(), "hub");

    let (verbose_text, _) = source.run(&project_dir, &["remote", "-v"]);
    assert_eq!(verbose_text.code, 0);
    assert!(
        verbose_text
            .stdout
            .contains("hub\thttps://old.example.com/repos/7 (fetch)"),
        "{}",
        verbose_text.stdout
    );
    assert!(
        verbose_text
            .stdout
            .contains("hub\thttps://old.example.com/repos/7 (push)"),
        "{}",
        verbose_text.stdout
    );

    let verbose_json = source.json(&project_dir, &["remote", "-v"]);
    assert_eq!(verbose_json["bound"], true);
    assert_eq!(verbose_json["name"], "hub");
    assert_eq!(verbose_json["instance"], "https://old.example.com");
    assert_eq!(verbose_json["repoId"], REPO_ID);
    assert_eq!(verbose_json["url"], "https://old.example.com/repos/7");

    // 3. `dit remote set <url>` rebinds to the mock server URL.
    let new_url = source.url();
    let rebound = source.json(&project_dir, &["remote", "set", &new_url]);
    assert_eq!(rebound["from"], "https://old.example.com");
    assert_eq!(rebound["to"], new_url);

    let after_json = source.json(&project_dir, &["remote", "-v"]);
    assert_eq!(after_json["instance"], new_url);
}

#[test]
fn commit_with_rename_of_auto_detects_untracked_renamed_file() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Auto Rename Project", &[EMPTY]);
    let server = MockServer::route(|req| panic!("offline test hit {}", req.path_only()));
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    source.json(&project_dir, &["commit", "--no-push", "-m", "v1", EMPTY]);
    let original_set_id = Repo::open(&project_dir, &registry())
        .unwrap()
        .sets()
        .unwrap()
        .into_keys()
        .next()
        .unwrap();

    // Rename on disk and edit tempo, then omit the new filename positional arg.
    fs::rename(
        project_dir.join(EMPTY),
        project_dir.join("Renamed Song.als"),
    )
    .unwrap();
    set_tempo(&project_dir.join("Renamed Song.als"), "140");

    let (done, _) = source.run(
        &project_dir,
        &[
            "commit",
            "--no-push",
            "-m",
            "renamed automatically",
            "--rename-of",
            "Empty Set",
        ],
    );
    assert_eq!(done.code, 0, "{:?}", done.refusal);
    assert!(
        done.stdout
            .contains("Renamed from Empty Set.als (lineage preserved)."),
        "{}",
        done.stdout
    );
    let sets = Repo::open(&project_dir, &registry())
        .unwrap()
        .sets()
        .unwrap();
    assert_eq!(
        sets.get(&original_set_id).map(String::as_str),
        Some("Renamed Song.als")
    );
}

#[test]
fn branch_delete_keep_file_and_clone_mismatched_instance_url() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Keep File Project", &[EMPTY]);
    let server = MockServer::route(|req| panic!("unexpected request {}", req.path_only()));
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    source.json(&project_dir, &["commit", "--no-push", "-m", "init", EMPTY]);
    source.json(&project_dir, &["branch", "scratch"]);
    assert!(project_dir.join("Empty Set @scratch.als").is_file());

    let (deleted, _) = source.run(&project_dir, &["branch", "-d", "scratch", "--keep-file"]);
    assert_eq!(deleted.code, 0, "{:?}", deleted.refusal);
    assert!(deleted.stdout.contains("file kept"), "{}", deleted.stdout);
    assert!(
        project_dir.join("Empty Set @scratch.als").is_file(),
        "--keep-file must leave the .als file on disk"
    );

    // Cloning a URL from another instance refuses before hitting the hub.
    let (mismatch, _) = source.run(root.path(), &["clone", "https://other.example.com/repos/7"]);
    assert_eq!(mismatch.code, 1);
    assert!(
        mismatch
            .refusal
            .as_deref()
            .unwrap_or_default()
            .contains("https://other.example.com"),
        "{:?}",
        mismatch.refusal
    );
}

#[test]
fn commit_rename_of_rolls_back_on_commit_error() {
    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Rollback Project", &[EMPTY]);
    let server = MockServer::route(|req| {
        panic!(
            "no network requests should happen under --no-push, got {} {}",
            req.method,
            req.path_only()
        )
    });
    let source = MockSource::new(server);

    source.run(&project_dir, &["init"]);
    source.json(&project_dir, &["commit", "--no-push", "-m", "init", EMPTY]);

    // Copy the identical set bytes to a new filename -> rename_set would move sets.toml,
    // then `repo.commit` fails with NothingToCommit; sets.toml must be rolled back!
    fs::copy(project_dir.join(EMPTY), project_dir.join("Renamed.als")).unwrap();
    fs::remove_file(project_dir.join(EMPTY)).unwrap();
    let (failed, _) = source.run(
        &project_dir,
        &[
            "commit",
            "--no-push",
            "--rename-of",
            EMPTY,
            "Renamed.als",
            "-m",
            "no changes",
        ],
    );
    assert_eq!(failed.code, 1, "unchanged renamed file should fail commit");
    let sets_after = fs::read_to_string(project_dir.join(".dit/sets.toml")).unwrap();
    assert!(
        sets_after.contains(EMPTY) && !sets_after.contains("Renamed.als"),
        "sets.toml must roll back on commit failure: {sets_after}"
    );
}

#[test]
fn offline_branch_and_set_mutations_queue_and_replay_on_next_push() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let root = tempfile::tempdir().unwrap();
    let project_dir = copy_fixture_project(root.path(), "Offline Sync Project", &[EMPTY]);

    let hub_online = Arc::new(AtomicBool::new(true));
    let hub_online_srv = hub_online.clone();
    let server_requests = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let log = server_requests.clone();
    let server = MockServer::route(move |req| {
        log.lock()
            .unwrap()
            .push((req.method.clone(), req.path_only().to_string()));
        if !hub_online_srv.load(Ordering::SeqCst) {
            return Reply::json(503, r#"{"error":"hub offline"}"#);
        }
        match (req.method.as_str(), req.path_only()) {
            ("GET", "/api/dit/v1/repos/7") => Reply::json(
                200,
                r#"{"id":7,"projectId":1,"name":"Offline Sync Project","pushSamples":false,"pushSamplesForced":false,"sets":[]}"#,
            ),
            ("POST", "/api/dit/v1/repos/7/sets") => Reply::json(200, r#"{"sessionId":11}"#),
            ("POST", "/api/dit/v1/repos/7/saves") => Reply::json(200, r#"{"saved":1}"#),
            ("POST", "/api/dit/v1/repos/7/objects/missing") => {
                Reply::json(200, r#"{"missing":[],"claimed":[]}"#)
            }
            ("POST", "/api/dit/v1/repos/7/commits") => Reply::json(200, r#"{"inserted":1}"#),
            ("POST", p) if p.starts_with("/api/dit/v1/repos/7/sets/") && p.ends_with("/rename") => {
                let body = req.json();
                Reply::json(
                    200,
                    json!({
                        "sessionId": 11,
                        "ditSetId": p.trim_start_matches("/api/dit/v1/repos/7/sets/").trim_end_matches("/rename"),
                        "name": body["newFileName"],
                        "localFilepath": body["localFilepath"],
                    })
                    .to_string(),
                )
            }
            ("PATCH", path) if path.starts_with("/api/dit/v1/repos/7/sets/") => {
                let body = req.json();
                let new_name = body["name"].as_str().unwrap_or("renamed");
                Reply::json(
                    200,
                    json!({"id": 9, "name": new_name, "headCommitHash": null}).to_string(),
                )
            }
            ("DELETE", path) if path.starts_with("/api/dit/v1/repos/7/sets/") => {
                Reply::json(204, "")
            }
            other => panic!("unexpected {other:?}"),
        }
    });

    // 1. Online init, bind, commit, branch, and push.
    let source = MockSource::new(server);
    source.run(&project_dir, &["init"]);
    Repo::open(&project_dir, &registry())
        .unwrap()
        .bind_remote(&RemoteBinding {
            instance: source.url(),
            repo: REPO_ID,
        })
        .unwrap();
    source.json(&project_dir, &["commit", "-m", "initial", EMPTY]);
    source.json(&project_dir, &["branch", "feat"]);
    source.json(&project_dir, &["branch", "trash"]);

    // 2. Take hub offline, then rename (`branch -m`), delete (`branch -d`), and `--rename-of --no-push`.
    hub_online.store(false, Ordering::SeqCst);
    let (ren, _) = source.run(&project_dir, &["branch", "-m", "feat", "feat2"]);
    assert_eq!(ren.code, 0, "{:?}", ren.refusal);
    let (del, _) = source.run(&project_dir, &["branch", "-d", "trash"]);
    assert_eq!(del.code, 0, "{:?}", del.refusal);

    // Also test offline/no-push `commit --rename-of` queueing a set rename for the next push.
    fs::rename(
        project_dir.join(EMPTY),
        project_dir.join("Offline Renamed.als"),
    )
    .unwrap();
    set_tempo(&project_dir.join("Offline Renamed.als"), "138");
    let (ren_commit, _) = source.run(
        &project_dir,
        &[
            "commit",
            "--no-push",
            "--rename-of",
            EMPTY,
            "Offline Renamed.als",
            "-m",
            "renamed offline",
        ],
    );
    assert_eq!(ren_commit.code, 0, "{:?}", ren_commit.refusal);

    // 3. Bring hub back online: `dit push` must replay branch rename, branch delete, and set rename!
    hub_online.store(true, Ordering::SeqCst);
    server_requests.lock().unwrap().clear();
    let (pushed, _) = source.run(&project_dir, &["push"]);
    assert_eq!(pushed.code, 0, "{:?}", pushed.refusal);

    let seen = server_requests.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(m, p)| m == "PATCH" && p.contains("/branches/feat")),
        "expected queued branch rename replay on push: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|(m, p)| m == "DELETE" && p.contains("/branches/trash")),
        "expected queued branch delete replay on push: {seen:?}"
    );
    assert!(
        seen.iter().any(|(m, p)| m == "POST"
            && p.starts_with("/api/dit/v1/repos/7/sets/")
            && p.ends_with("/rename")),
        "expected queued set rename replay on push: {seen:?}"
    );
    assert!(
        !project_dir.join(".dit/pending-hub.json").exists(),
        "pending-hub.json must be cleaned up after replay"
    );
}
