//! Integration tests for `dit-conformance` against an in-process mock hub.
//!
//! Verifies both that a conforming hub passes all 12 black-box protocol checks
//! (including `409 machine_not_registered` handshake and `X-Dit-Protocol-Version`)
//! and that a non-conforming hub produces clear failures and non-zero exit codes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use dit_conformance::pack::{MAX_OBJECT_BYTES, RECORD_HEADER_BYTES, encode_raw_record};
use dit_conformance::{SuiteConfig, run_suite};
use dit_core::store::{ObjectId, ObjectKind};
use serde_json::{Value, json};

#[derive(Default)]
struct Faults {
    /// Echo an unsupported `X-Dit-Protocol-Version` response header.
    bad_protocol_version: bool,
    /// Allow unauthenticated `GET /api/dit/v1/limits`.
    skip_auth_check: bool,
    /// Corrupt one byte of a fetched object pack.
    corrupt_fetch_pack: bool,
    /// Require `PUT /api/machines/:id` before accepting saves/commits/segments.
    require_machine_registration: bool,
}

#[derive(Default)]
struct HubState {
    expected_token: String,
    faults: Faults,
    registered_machines: HashSet<String>,
    next_repo_id: i64,
    next_session_id: i64,
    next_commit_id: i64,
    next_branch_id: i64,
    repos: HashMap<i64, MockRepo>,
    /// Global object store: hash -> (kind byte, zstd frame).
    objects: HashMap<ObjectId, (u8, Vec<u8>)>,
    /// Per-repo held object hashes.
    repo_objects: HashMap<i64, HashSet<ObjectId>>,
    /// Per-session saves by hash.
    session_saves: HashMap<i64, HashMap<String, Value>>,
    /// Per-session active branches: name -> MockBranch.
    session_branches: HashMap<i64, BTreeMap<String, MockBranch>>,
    /// All commits by numeric id.
    commits_by_id: HashMap<i64, MockCommit>,
    /// Per-session commit ids in insertion order.
    session_commits: HashMap<i64, Vec<i64>>,
}

struct MockRepo {
    id: i64,
    project_id: i64,
    name: String,
    sets: BTreeMap<String, MockSet>,
}

struct MockSet {
    dit_set_id: String,
    session_id: i64,
    session_name: String,
}

#[derive(Clone)]
struct MockBranch {
    id: i64,
    name: String,
    head_commit_hash: Option<String>,
    save_hash: Option<String>,
}

#[derive(Clone)]
struct MockCommit {
    id: i64,
    hash: String,
    parent_hash: Option<String>,
    merge_parent_hash: Option<String>,
    save_hash: String,
    message: String,
    kind: String,
    branch: String,
    dit_set_id: String,
    repo_id: i64,
    session_id: i64,
}

struct MockHub {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHub {
    fn start(token: &str, faults: Faults) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(Mutex::new(HubState {
            expected_token: token.to_string(),
            faults,
            next_repo_id: 10,
            next_session_id: 100,
            next_commit_id: 1000,
            next_branch_id: 1,
            ..HubState::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let state = state.clone();
                        thread::spawn(move || handle_connection(stream, &state));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    content_type: &'static str,
    protocol_version: String,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(status: u16, value: Value, version: &str) -> Self {
        Self {
            status,
            content_type: "application/json",
            protocol_version: version.to_string(),
            body: serde_json::to_vec(&value).expect("serialize json"),
        }
    }

    fn error(status: u16, msg: &str, code: Option<&str>, details: Option<Value>, v: &str) -> Self {
        let mut obj = json!({ "error": msg });
        if let Some(code) = code {
            obj["code"] = json!(code);
        }
        if let Some(details) = details {
            obj["details"] = details;
        }
        Self::json(status, obj, v)
    }

    fn bytes(status: u16, bytes: Vec<u8>, version: &str) -> Self {
        Self {
            status,
            content_type: "application/octet-stream",
            protocol_version: version.to_string(),
            body: bytes,
        }
    }

    fn no_content(version: &str) -> Self {
        Self {
            status: 204,
            content_type: "application/json",
            protocol_version: version.to_string(),
            body: Vec::new(),
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<HubState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    while let Some(req) = read_request(&mut reader) {
        let resp = {
            let mut st = state.lock().expect("lock state");
            dispatch(&mut st, &req)
        };
        if write_response(&mut stream, &resp).is_err() {
            break;
        }
        if req
            .headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"))
        {
            break;
        }
    }
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Option<HttpRequest> {
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return None;
    }

    Some(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        426 => "Upgrade Required",
        _ => "Status",
    };
    write!(
        stream,
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Dit-Protocol-Version: {}\r\nConnection: keep-alive\r\n\r\n",
        resp.status,
        resp.content_type,
        resp.body.len(),
        resp.protocol_version
    )?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body)?;
    }
    stream.flush()
}

fn dispatch(st: &mut HubState, req: &HttpRequest) -> HttpResponse {
    let version = if st.faults.bad_protocol_version {
        "99"
    } else {
        "1"
    };

    let path_only = req.path.split('?').next().unwrap_or(&req.path);
    let is_v1 = path_only.starts_with("/api/dit/v1/");

    if is_v1
        && let Some(req_ver) = req.headers.get("x-dit-protocol-version")
        && req_ver.trim() != "1"
    {
        return HttpResponse::error(
            426,
            "Unsupported protocol version",
            Some("unsupported_protocol_version"),
            Some(json!({ "supported": [1] })),
            version,
        );
    }

    let expected_auth = format!("Bearer {}", st.expected_token);
    let authed = req.headers.get("authorization").map(String::as_str) == Some(&expected_auth);
    if !authed && !st.faults.skip_auth_check {
        return HttpResponse::error(401, "Not signed in", None, None, version);
    }

    let stripped = if is_v1 {
        path_only.strip_prefix("/api/dit/v1").unwrap_or(path_only)
    } else {
        path_only.strip_prefix("/api").unwrap_or(path_only)
    };
    let segs: Vec<&str> = stripped.trim_start_matches('/').split('/').collect();

    match (req.method.as_str(), is_v1, segs.as_slice()) {
        ("GET", true, ["limits"]) => HttpResponse::json(
            200,
            json!({
                "protocolVersion": 1,
                "maxBytes": 134_217_728u64,
                "pushSamplesEverywhere": false
            }),
            version,
        ),
        ("GET", false, ["me", "projects"]) => {
            HttpResponse::json(200, json!([{ "id": 1, "name": "Mock Project" }]), version)
        }
        ("PUT", false, ["machines", id]) => {
            st.registered_machines.insert((*id).to_string());
            HttpResponse::json(200, json!({ "id": id, "online": true }), version)
        }
        ("POST", false, ["projects", pid, "repos"]) => {
            let project_id: i64 = pid.parse().unwrap_or(1);
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let name = body["name"].as_str().unwrap_or("repo").to_string();
            let id = st.next_repo_id;
            st.next_repo_id += 1;
            st.repos.insert(
                id,
                MockRepo {
                    id,
                    project_id,
                    name,
                    sets: BTreeMap::new(),
                },
            );
            st.repo_objects.insert(id, HashSet::new());
            HttpResponse::json(201, repo_json(st, id), version)
        }
        ("GET", true, ["repos", rid]) => {
            let repo_id: i64 = rid.parse().unwrap_or(-1);
            if !st.repos.contains_key(&repo_id) {
                return HttpResponse::error(404, "Repo not found", None, None, version);
            }
            HttpResponse::json(200, repo_json(st, repo_id), version)
        }
        ("POST", true, ["repos", rid, "sets"]) => {
            let repo_id: i64 = rid.parse().unwrap_or(-1);
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let set_id = body["ditSetId"].as_str().unwrap_or("").to_string();
            let file_name = body["fileName"].as_str().unwrap_or("Set.als").to_string();
            let Some(repo) = st.repos.get_mut(&repo_id) else {
                return HttpResponse::error(404, "Repo not found", None, None, version);
            };
            if let Some(existing) = repo.sets.get(&set_id) {
                return HttpResponse::json(
                    200,
                    json!({ "ditSetId": existing.dit_set_id, "sessionId": existing.session_id }),
                    version,
                );
            }
            let session_id = st.next_session_id;
            st.next_session_id += 1;
            let session_name = file_name.trim_end_matches(".als").to_string();
            repo.sets.insert(
                set_id.clone(),
                MockSet {
                    dit_set_id: set_id.clone(),
                    session_id,
                    session_name,
                },
            );
            HttpResponse::json(
                201,
                json!({ "ditSetId": set_id, "sessionId": session_id }),
                version,
            )
        }
        ("POST", true, ["repos", rid, "objects", "missing"]) => {
            let repo_id: i64 = rid.parse().unwrap_or(-1);
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let held = st.repo_objects.entry(repo_id).or_default();
            let mut seen = HashSet::new();
            let mut missing = Vec::new();
            for val in body["hashes"].as_array().into_iter().flatten() {
                if let Some(h) = val.as_str()
                    && let Ok(id) = h.parse::<ObjectId>()
                    && seen.insert(id)
                    && !held.contains(&id)
                {
                    missing.push(id.to_string());
                }
            }
            HttpResponse::json(200, json!({ "missing": missing, "claimed": [] }), version)
        }
        ("POST", true, ["repos", rid, "objects"]) => {
            handle_pack_upload(st, rid, &req.body, version)
        }
        ("POST", true, ["repos", rid, "objects", "fetch"]) => {
            handle_pack_fetch(st, rid, &req.body, version)
        }
        ("POST", true, ["repos", rid, "saves"]) => {
            if let Some(err) = check_machine(st, req, version) {
                return err;
            }
            handle_push_saves(st, rid, &req.body, version)
        }
        ("POST", true, ["repos", rid, "segments"]) => {
            if let Some(err) = check_machine(st, req, version) {
                return err;
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let count = body["segments"].as_array().map_or(0, Vec::len);
            let _ = rid;
            HttpResponse::json(200, json!({ "recorded": count }), version)
        }
        ("POST", true, ["repos", rid, "commits"]) => {
            if let Some(err) = check_machine(st, req, version) {
                return err;
            }
            handle_push_commits(st, rid, &req.body, version)
        }
        ("PATCH", true, ["repos", rid, "sets", set_id, "branches", branch]) => {
            handle_rename_branch(st, rid, set_id, branch, &req.body, version)
        }
        ("DELETE", true, ["repos", rid, "sets", set_id, "branches", branch]) => {
            handle_delete_branch(st, rid, set_id, branch, version)
        }
        ("GET", true, ["repos", rid, "sets", set_id, "branches"]) => {
            let repo_id: i64 = rid.parse().unwrap_or(-1);
            let Some(session_id) = find_session(st, repo_id, set_id) else {
                return HttpResponse::error(404, "Set not found", None, None, version);
            };
            let list: Vec<Value> = st
                .session_branches
                .get(&session_id)
                .into_iter()
                .flat_map(|m| m.values())
                .map(|b| {
                    json!({
                        "id": b.id,
                        "name": b.name,
                        "headCommitHash": b.head_commit_hash,
                        "isCurrent": b.name == "main",
                        "lastCommitAt": null,
                        "lastSaveAt": null,
                        "commitCount": 1,
                        "saveCount": 1
                    })
                })
                .collect();
            HttpResponse::json(200, Value::Array(list), version)
        }
        ("GET", true, ["repos", rid, "sets", set_id, "commits"]) => {
            let repo_id: i64 = rid.parse().unwrap_or(-1);
            let Some(session_id) = find_session(st, repo_id, set_id) else {
                return HttpResponse::error(404, "Set not found", None, None, version);
            };
            let list: Vec<Value> = st
                .session_commits
                .get(&session_id)
                .into_iter()
                .flat_map(|ids| ids.iter().rev())
                .filter_map(|id| st.commits_by_id.get(id))
                .map(|c| {
                    json!({
                        "id": c.id,
                        "hash": c.hash,
                        "parentHash": c.parent_hash,
                        "mergeParentHash": c.merge_parent_hash,
                        "saveHash": c.save_hash,
                        "branch": c.branch,
                        "message": c.message,
                        "kind": c.kind,
                        "committedAt": "2026-10-21T06:13:09.604Z",
                        "authorName": "Mock User",
                        "machineName": "mock",
                        "samplesReferenced": 0,
                        "samplesHeld": 0,
                        "timeInSet": null,
                        "saves": []
                    })
                })
                .collect();
            HttpResponse::json(200, Value::Array(list), version)
        }
        ("GET", true, ["commits", cid]) => {
            let commit_id: i64 = cid.parse().unwrap_or(-1);
            let Some(c) = st.commits_by_id.get(&commit_id) else {
                return HttpResponse::error(404, "Commit not found", None, None, version);
            };
            HttpResponse::json(
                200,
                json!({
                    "id": c.id,
                    "hash": c.hash,
                    "parentHash": c.parent_hash,
                    "mergeParentHash": c.merge_parent_hash,
                    "saveHash": c.save_hash,
                    "message": c.message,
                    "kind": c.kind,
                    "committedAt": "2026-10-21T06:13:09.604Z",
                    "branch": c.branch,
                    "ditSetId": c.dit_set_id,
                    "repoId": c.repo_id,
                    "repoName": "mock",
                    "projectId": 1,
                    "sessionId": c.session_id,
                    "sessionName": "Conformance"
                }),
                version,
            )
        }
        _ => HttpResponse::error(404, "Route not found", None, None, version),
    }
}

fn check_machine(st: &HubState, req: &HttpRequest, version: &str) -> Option<HttpResponse> {
    if !st.faults.require_machine_registration {
        return None;
    }
    let id = req.headers.get("x-machine-id");
    if id.is_some_and(|mid| st.registered_machines.contains(mid)) {
        return None;
    }
    Some(HttpResponse::error(
        409,
        "This machine is not registered with the hub.",
        Some("machine_not_registered"),
        None,
        version,
    ))
}

fn repo_json(st: &HubState, repo_id: i64) -> Value {
    let repo = &st.repos[&repo_id];
    let sets: Vec<Value> = repo
        .sets
        .values()
        .map(|s| {
            let branches: Vec<Value> = st
                .session_branches
                .get(&s.session_id)
                .into_iter()
                .flat_map(|m| m.values())
                .map(|b| {
                    json!({
                        "name": b.name,
                        "headCommitHash": b.head_commit_hash,
                        "saveHash": b.save_hash,
                        "tip": null
                    })
                })
                .collect();
            json!({
                "ditSetId": s.dit_set_id,
                "sessionId": s.session_id,
                "sessionName": s.session_name,
                "relativePath": format!("{}.als", s.session_name),
                "currentBranch": "main",
                "branches": branches
            })
        })
        .collect();
    json!({
        "id": repo.id,
        "projectId": repo.project_id,
        "name": repo.name,
        "sets": sets,
        "pushSamples": false,
        "pushSamplesForced": false
    })
}

fn handle_pack_upload(st: &mut HubState, rid: &str, body: &[u8], version: &str) -> HttpResponse {
    let repo_id: i64 = rid.parse().unwrap_or(-1);
    let mut rest = body;
    let mut stored = 0usize;
    let mut known = 0usize;

    while !rest.is_empty() {
        let Some(header) = rest.get(..RECORD_HEADER_BYTES) else {
            return HttpResponse::error(400, "Pack is truncated", None, None, version);
        };
        let id = ObjectId::from_bytes(header[..32].try_into().expect("32 bytes"));
        let kind_byte = header[32];
        let len = u32::from_le_bytes(header[33..37].try_into().expect("4 bytes")) as usize;
        if len > MAX_OBJECT_BYTES {
            return HttpResponse::error(413, "Object too large", None, None, version);
        }
        let Some(kind) = ObjectKind::from_byte(kind_byte) else {
            return HttpResponse::error(400, "Unknown object kind", None, None, version);
        };
        let Some(frame) = rest.get(RECORD_HEADER_BYTES..RECORD_HEADER_BYTES + len) else {
            return HttpResponse::error(400, "Pack is truncated", None, None, version);
        };
        rest = &rest[RECORD_HEADER_BYTES + len..];

        let Ok(raw) = zstd::decode_all(frame) else {
            return HttpResponse::error(400, "Not one zstd frame", None, None, version);
        };
        if raw.first() != Some(&kind_byte) {
            return HttpResponse::error(400, "Kind byte mismatch", None, None, version);
        }
        if ObjectId::of(kind, &raw[1..]) != id {
            return HttpResponse::error(400, "Hash mismatch", None, None, version);
        }

        let repo_set = st.repo_objects.entry(repo_id).or_default();
        if let std::collections::hash_map::Entry::Vacant(e) = st.objects.entry(id) {
            e.insert((kind_byte, frame.to_vec()));
            repo_set.insert(id);
            stored += 1;
        } else {
            repo_set.insert(id);
            known += 1;
        }
    }

    HttpResponse::json(200, json!({ "stored": stored, "known": known }), version)
}

fn handle_pack_fetch(st: &HubState, rid: &str, body: &[u8], version: &str) -> HttpResponse {
    let repo_id: i64 = rid.parse().unwrap_or(-1);
    let parsed: Value = serde_json::from_slice(body).unwrap_or_default();
    let held = st.repo_objects.get(&repo_id);
    let mut seen = HashSet::new();
    let mut asked = Vec::new();
    for val in parsed["hashes"].as_array().into_iter().flatten() {
        if let Some(h) = val.as_str()
            && let Ok(id) = h.parse::<ObjectId>()
            && seen.insert(id)
        {
            asked.push(id);
        }
    }
    let missing: Vec<String> = asked
        .iter()
        .filter(|id| !held.is_some_and(|set| set.contains(id)))
        .map(ToString::to_string)
        .collect();
    if !missing.is_empty() {
        return HttpResponse::error(
            409,
            "The repo does not hold all objects asked for",
            Some("objects_missing"),
            Some(json!({ "hashes": missing })),
            version,
        );
    }

    let mut out = Vec::new();
    for id in asked {
        let (kind_byte, frame) = &st.objects[&id];
        let mut frame = frame.clone();
        if st.faults.corrupt_fetch_pack && !frame.is_empty() {
            frame[0] ^= 0xff;
        }
        out.extend_from_slice(&encode_raw_record(&id, *kind_byte, &frame));
    }
    HttpResponse::bytes(200, out, version)
}

fn find_session(st: &HubState, repo_id: i64, set_id: &str) -> Option<i64> {
    st.repos
        .get(&repo_id)
        .and_then(|r| r.sets.get(set_id))
        .map(|s| s.session_id)
}

fn ensure_branch(st: &mut HubState, session_id: i64, branch: &str) {
    let branches = st.session_branches.entry(session_id).or_default();
    if !branches.contains_key(branch) {
        let id = st.next_branch_id;
        st.next_branch_id += 1;
        branches.insert(
            branch.to_string(),
            MockBranch {
                id,
                name: branch.to_string(),
                head_commit_hash: None,
                save_hash: None,
            },
        );
    }
}

fn handle_push_saves(st: &mut HubState, rid: &str, body: &[u8], version: &str) -> HttpResponse {
    let repo_id: i64 = rid.parse().unwrap_or(-1);
    let parsed: Value = serde_json::from_slice(body).unwrap_or_default();
    let set_id = parsed["ditSetId"].as_str().unwrap_or("");
    let branch = parsed["branch"].as_str().unwrap_or("main");
    let Some(session_id) = find_session(st, repo_id, set_id) else {
        return HttpResponse::error(404, "Set not adopted", None, None, version);
    };
    ensure_branch(st, session_id, branch);
    let saves = parsed["saves"].as_array().cloned().unwrap_or_default();
    let map = st.session_saves.entry(session_id).or_default();
    for save in &saves {
        if let Some(hash) = save["hash"].as_str() {
            map.insert(hash.to_string(), save.clone());
        }
    }
    HttpResponse::json(200, json!({ "saved": saves.len() }), version)
}

fn handle_push_commits(st: &mut HubState, rid: &str, body: &[u8], version: &str) -> HttpResponse {
    let repo_id: i64 = rid.parse().unwrap_or(-1);
    let parsed: Value = serde_json::from_slice(body).unwrap_or_default();
    let set_id = parsed["ditSetId"].as_str().unwrap_or("");
    let branch = parsed["branch"].as_str().unwrap_or("main");
    let Some(session_id) = find_session(st, repo_id, set_id) else {
        return HttpResponse::error(404, "Set not adopted", None, None, version);
    };
    ensure_branch(st, session_id, branch);

    let commits = parsed["commits"].as_array().cloned().unwrap_or_default();
    let held = st.repo_objects.get(&repo_id).cloned().unwrap_or_default();
    let recorded_saves = st
        .session_saves
        .get(&session_id)
        .cloned()
        .unwrap_or_default();

    // Check lineageObjects for all commits (including replays).
    for c in &commits {
        let mut missing_lineage = Vec::new();
        for h in c["lineageObjects"].as_array().into_iter().flatten() {
            if let Some(s) = h.as_str()
                && let Ok(oid) = s.parse::<ObjectId>()
                && !held.contains(&oid)
            {
                missing_lineage.push(s.to_string());
            }
        }
        if !missing_lineage.is_empty() {
            return HttpResponse::error(
                400,
                "Lineage objects this repo cannot serve",
                Some("lineage_not_held"),
                Some(json!({ "hashes": missing_lineage })),
                version,
            );
        }
    }

    let mut existing_hashes: HashSet<String> = st
        .session_commits
        .get(&session_id)
        .into_iter()
        .flatten()
        .filter_map(|id| st.commits_by_id.get(id).map(|c| c.hash.clone()))
        .collect();

    let fresh: Vec<&Value> = commits
        .iter()
        .filter(|c| !existing_hashes.contains(c["hash"].as_str().unwrap_or("")))
        .collect();
    if fresh.is_empty() {
        return HttpResponse::json(200, json!({ "inserted": 0 }), version);
    }

    let mut head = st
        .session_branches
        .get(&session_id)
        .and_then(|m| m.get(branch))
        .and_then(|b| b.head_commit_hash.clone());
    if head.is_none()
        && let Some(first_parent) = fresh[0]["parentHash"].as_str()
        && existing_hashes.contains(first_parent)
    {
        head = Some(first_parent.to_string());
    }

    let mut inserted = 0usize;
    for c in fresh {
        let parent_hash = c["parentHash"].as_str().map(ToString::to_string);
        if head != parent_hash {
            return HttpResponse::error(409, "not a fast-forward", None, None, version);
        }
        let merge_parent_hash = c["mergeParentHash"].as_str().map(ToString::to_string);
        if let Some(mp) = &merge_parent_hash
            && !existing_hashes.contains(mp)
        {
            return HttpResponse::error(409, "Merge parent commit not found", None, None, version);
        }
        for s in c["saves"].as_array().into_iter().flatten() {
            let sh = s["hash"].as_str().unwrap_or("");
            if !recorded_saves.contains_key(sh) {
                return HttpResponse::error(
                    409,
                    "Saves not recorded in this session",
                    None,
                    None,
                    version,
                );
            }
            for obj in s["objects"].as_array().into_iter().flatten() {
                if let Some(oh) = obj.as_str()
                    && let Ok(oid) = oh.parse::<ObjectId>()
                    && !held.contains(&oid)
                {
                    return HttpResponse::error(
                        409,
                        "Objects not held by this repo",
                        None,
                        None,
                        version,
                    );
                }
            }
        }

        let cid = st.next_commit_id;
        st.next_commit_id += 1;
        let hash = c["hash"].as_str().unwrap_or("").to_string();
        let save_hash = c["saveHash"].as_str().unwrap_or("").to_string();
        st.commits_by_id.insert(
            cid,
            MockCommit {
                id: cid,
                hash: hash.clone(),
                parent_hash,
                merge_parent_hash,
                save_hash: save_hash.clone(),
                message: c["message"].as_str().unwrap_or("").to_string(),
                kind: c["kind"].as_str().unwrap_or("user").to_string(),
                branch: branch.to_string(),
                dit_set_id: set_id.to_string(),
                repo_id,
                session_id,
            },
        );
        st.session_commits.entry(session_id).or_default().push(cid);
        existing_hashes.insert(hash.clone());
        head = Some(hash.clone());
        if let Some(b) = st
            .session_branches
            .get_mut(&session_id)
            .and_then(|m| m.get_mut(branch))
        {
            b.head_commit_hash = Some(hash);
            b.save_hash = Some(save_hash);
        }
        inserted += 1;
    }

    HttpResponse::json(201, json!({ "inserted": inserted }), version)
}

fn handle_rename_branch(
    st: &mut HubState,
    rid: &str,
    set_id: &str,
    branch: &str,
    body: &[u8],
    version: &str,
) -> HttpResponse {
    let repo_id: i64 = rid.parse().unwrap_or(-1);
    let parsed: Value = serde_json::from_slice(body).unwrap_or_default();
    let new_name = parsed["name"].as_str().unwrap_or("");
    if branch.eq_ignore_ascii_case("main")
        || new_name.eq_ignore_ascii_case("main")
        || dit_core::repo::check_branch_name(new_name).is_err()
    {
        return HttpResponse::error(400, "Invalid branch rename", None, None, version);
    }
    let Some(session_id) = find_session(st, repo_id, set_id) else {
        return HttpResponse::error(404, "Set not found", None, None, version);
    };
    let branches = st.session_branches.entry(session_id).or_default();
    if !branches.contains_key(branch) {
        return HttpResponse::error(404, "Branch not found", None, None, version);
    }
    if branches
        .keys()
        .any(|existing| existing != branch && existing.eq_ignore_ascii_case(new_name))
    {
        return HttpResponse::error(409, "Branch already exists", None, None, version);
    }
    let mut entry = branches.remove(branch).expect("branch present");
    entry.name = new_name.to_string();
    let resp = json!({
        "id": entry.id,
        "name": entry.name,
        "headCommitHash": entry.head_commit_hash
    });
    branches.insert(new_name.to_string(), entry);
    HttpResponse::json(200, resp, version)
}

fn handle_delete_branch(
    st: &mut HubState,
    rid: &str,
    set_id: &str,
    branch: &str,
    version: &str,
) -> HttpResponse {
    let repo_id: i64 = rid.parse().unwrap_or(-1);
    if branch.eq_ignore_ascii_case("main") {
        return HttpResponse::error(400, "Cannot delete main branch", None, None, version);
    }
    let Some(session_id) = find_session(st, repo_id, set_id) else {
        return HttpResponse::error(404, "Set not found", None, None, version);
    };
    let removed = st
        .session_branches
        .get_mut(&session_id)
        .and_then(|m| m.remove(branch));
    if removed.is_none() {
        return HttpResponse::error(404, "Branch not found", None, None, version);
    }
    HttpResponse::no_content(version)
}

#[test]
fn conforming_hub_passes_full_suite_and_cli_binary() {
    let hub = MockHub::start(
        "secret-conformance-token",
        Faults {
            require_machine_registration: true,
            ..Faults::default()
        },
    );

    let report = run_suite(&SuiteConfig {
        hub_url: hub.url.clone(),
        api_prefix: "/api/dit/v1".to_string(),
        token: "secret-conformance-token".to_string(),
        project_id: None,
        repo_id: None,
        machine_id: None,
        machine_name: None,
        fail_fast: false,
    })
    .expect("suite executes");

    assert!(
        report.all_passed(),
        "expected all cases to pass, got: {report:#?}"
    );
    assert_eq!(report.passed, 12);
    assert_eq!(report.failed, 0);
    assert_eq!(report.skipped, 0);

    // Also exercise the compiled binary with `--token-file` and `--json`.
    let dir = tempfile::tempdir().expect("tempdir");
    let token_path = dir.path().join("token.txt");
    std::fs::write(&token_path, "secret-conformance-token\n").expect("write token");

    let output = Command::new(env!("CARGO_BIN_EXE_dit-conformance"))
        .arg(&hub.url)
        .arg("--token-file")
        .arg(&token_path)
        .arg("--json")
        .output()
        .expect("spawn dit-conformance");
    assert!(
        output.status.success(),
        "CLI failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert_eq!(parsed["passed"], 12);
    assert_eq!(parsed["failed"], 0);
}

#[test]
fn non_conforming_hub_fails_specific_cases_with_nonzero_exit() {
    let hub = MockHub::start(
        "tok",
        Faults {
            skip_auth_check: true,
            corrupt_fetch_pack: true,
            ..Faults::default()
        },
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let token_path = dir.path().join("token.txt");
    std::fs::write(&token_path, "tok").expect("write token");

    let output = Command::new(env!("CARGO_BIN_EXE_dit-conformance"))
        .arg(&hub.url)
        .arg("--token-file")
        .arg(&token_path)
        .output()
        .expect("spawn dit-conformance");
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[FAIL] auth.unauthenticated_rejected"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[FAIL] fetch.objects_round_trip_and_missing"),
        "{stdout}"
    );
}

#[test]
fn unsupported_protocol_version_header_fails_suite() {
    let hub = MockHub::start(
        "tok",
        Faults {
            bad_protocol_version: true,
            ..Faults::default()
        },
    );

    let report = run_suite(&SuiteConfig {
        hub_url: hub.url.clone(),
        api_prefix: "/api/dit/v1".to_string(),
        token: "tok".to_string(),
        project_id: None,
        repo_id: None,
        machine_id: None,
        machine_name: None,
        fail_fast: true,
    })
    .expect("suite executes");

    assert!(!report.all_passed());
    assert!(
        report.cases.iter().any(|c| !c.passed
            && c.error
                .as_deref()
                .unwrap_or("")
                .contains("X-Dit-Protocol-Version")),
        "{report:#?}"
    );
}

#[test]
fn missing_token_file_exits_nonzero() {
    let output = Command::new(env!("CARGO_BIN_EXE_dit-conformance"))
        .arg("http://127.0.0.1:9")
        .arg("--token-file")
        .arg("/nonexistent/path/to/token.txt")
        .output()
        .expect("spawn dit-conformance");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("could not read token file"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
