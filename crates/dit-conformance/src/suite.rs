//! Black-box conformance test cases exercising the dit HTTP hub protocol:
//! authentication, repository bootstrap, object negotiation, pack upload &
//! validation, saves/commits/segments push, error semantics, object fetch,
//! branch lifecycle, restore DAG + layered fetch, and raw unreadable saves.

use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use dit_core::meta::{SampleRef, SetMeta};
use dit_core::repo::{Commit, CommitKind, Save};
use dit_core::store::{ObjectId, ObjectKind, decode_chunked, decode_tree};
use serde::{Deserialize, Serialize};

use crate::client::{HubClient, encode_uri_component, random_hex_id};
use crate::pack::{
    BuiltCommitBundle, BuiltObject, DocumentCommitSpec, RawCommitSpec, build_document_commit,
    build_raw_commit, decode_and_verify_pack, dedup_ids, encode_pack, encode_raw_record,
    reassemble_leaf,
};

/// Configuration for running the conformance suite against a target hub.
#[derive(Debug, Clone)]
pub struct SuiteConfig {
    pub hub_url: String,
    pub api_prefix: String,
    pub token: String,
    pub project_id: Option<i64>,
    pub repo_id: Option<i64>,
    pub machine_id: Option<String>,
    pub machine_name: Option<String>,
    pub fail_fast: bool,
}

/// Outcome of one conformance test case.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseResult {
    pub name: String,
    pub passed: bool,
    pub skipped: bool,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregated report for the entire conformance run.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SuiteReport {
    pub hub_url: String,
    pub api_prefix: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cases: Vec<CaseResult>,
}

impl SuiteReport {
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

/// Shared state accumulated across ordered conformance cases.
struct Context {
    client: HubClient,
    project_id: Option<i64>,
    repo_id: Option<i64>,
    session_id: Option<i64>,
    set_id: String,
    set_file_name: String,
    base_ms: i64,
    max_upload_bytes: usize,
    commit1: BuiltCommitBundle,
    commit2: BuiltCommitBundle,
    alt_commit: BuiltCommitBundle,
    merge_commit: BuiltCommitBundle,
    raw_commit: BuiltCommitBundle,
}

impl Context {
    fn repo_id(&self) -> Result<i64, String> {
        self.repo_id
            .ok_or_else(|| "skipped: repository bootstrap failed".to_string())
    }

    fn session_id(&self) -> Result<i64, String> {
        self.session_id
            .ok_or_else(|| "skipped: set adoption failed".to_string())
    }
}

/// Runs the full black-box conformance suite against the configured hub.
pub fn run_suite(config: &SuiteConfig) -> Result<SuiteReport, String> {
    let machine_id = match &config.machine_id {
        Some(id) => id.clone(),
        None => random_hex_id(16)?,
    };
    let run_tag = random_hex_id(4)?;
    let machine_name = config
        .machine_name
        .clone()
        .unwrap_or_else(|| format!("dit-conformance-{run_tag}"));
    let set_id = random_hex_id(8)?;
    let set_file_name = format!("Conformance-{run_tag}.als");

    let client = HubClient::new(
        &config.hub_url,
        &config.api_prefix,
        config.token.clone(),
        machine_name.clone(),
        machine_id,
    )?;

    let base_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_760_000_000_000i64, |d| d.as_millis() as i64)
        - 60_000;

    let commit1 = build_document_commit(&DocumentCommitSpec {
        set_id: &set_id,
        branch: "main",
        parent: None,
        merge_parent: None,
        tempo: "120",
        message: "Initial conformance commit",
        machine: &machine_name,
        file_updated_at: base_ms + 1_000,
        committed_at: base_ms + 1_100,
        chunk_seed: 0x1001,
    })?;

    let commit2 = build_document_commit(&DocumentCommitSpec {
        set_id: &set_id,
        branch: "main",
        parent: Some(commit1.commit_obj.id),
        merge_parent: None,
        tempo: "128",
        message: "Bump tempo to 128",
        machine: &machine_name,
        file_updated_at: base_ms + 2_000,
        committed_at: base_ms + 2_100,
        chunk_seed: 0x2002,
    })?;

    let alt_commit = build_document_commit(&DocumentCommitSpec {
        set_id: &set_id,
        branch: "alt-mix",
        parent: Some(commit1.commit_obj.id),
        merge_parent: None,
        tempo: "124",
        message: "Explore alt-mix arrangement",
        machine: &machine_name,
        file_updated_at: base_ms + 3_000,
        committed_at: base_ms + 3_100,
        chunk_seed: 0x3003,
    })?;

    let merge_commit = build_document_commit(&DocumentCommitSpec {
        set_id: &set_id,
        branch: "main",
        parent: Some(commit2.commit_obj.id),
        merge_parent: Some(alt_commit.commit_obj.id),
        tempo: "126",
        message: "Merge alt-mix into main",
        machine: &machine_name,
        file_updated_at: base_ms + 4_000,
        committed_at: base_ms + 4_100,
        chunk_seed: 0x4004,
    })?;

    let raw_commit = build_raw_commit(RawCommitSpec {
        set_id: &set_id,
        branch: "raw-check",
        parent: Some(commit1.commit_obj.id),
        raw_bytes: b"UNREADABLE-BINARY-SET-BYTES-0123456789".to_vec(),
        message: "Record raw unreadable set",
        machine: &machine_name,
        file_updated_at: base_ms + 5_000,
        committed_at: base_ms + 5_100,
    })?;

    let mut ctx = Context {
        client,
        project_id: config.project_id,
        repo_id: config.repo_id,
        session_id: None,
        set_id,
        set_file_name,
        base_ms,
        max_upload_bytes: 0,
        commit1,
        commit2,
        alt_commit,
        merge_commit,
        raw_commit,
    };

    type CaseFn = fn(&mut Context) -> Result<(), String>;
    let schedule: &[(&str, CaseFn, bool)] = &[
        (
            "auth.unauthenticated_rejected",
            case_auth_unauthenticated,
            false,
        ),
        ("auth.bearer_accepted", case_auth_bearer, false),
        ("repo.bootstrap_and_adopt", case_repo_bootstrap, true),
        ("negotiate.missing_initial", case_negotiate_initial, true),
        (
            "push.pack_upload_and_idempotency",
            case_pack_upload_idempotent,
            true,
        ),
        (
            "push.pack_validation_errors",
            case_pack_validation_errors,
            false,
        ),
        ("push.saves_and_commits", case_push_saves_and_commits, true),
        (
            "push.commit_error_semantics",
            case_commit_error_semantics,
            false,
        ),
        (
            "fetch.objects_round_trip_and_missing",
            case_fetch_round_trip_and_missing,
            false,
        ),
        (
            "branches.fork_merge_rename_delete",
            case_branches_lifecycle,
            true,
        ),
        (
            "restore.commit_lookup_and_layered_fetch",
            case_restore_layered_fetch,
            false,
        ),
        ("push.raw_unreadable_save", case_raw_unreadable_save, false),
    ];

    let mut cases = Vec::with_capacity(schedule.len());
    let mut halted = false;

    for &(name, func, critical) in schedule {
        if halted {
            cases.push(CaseResult {
                name: name.to_string(),
                passed: false,
                skipped: true,
                duration_ms: 0,
                error: Some("skipped due to earlier critical failure".to_string()),
            });
            continue;
        }
        let started = Instant::now();
        let outcome = func(&mut ctx);
        let duration_ms = started.elapsed().as_millis() as u64;
        match outcome {
            Ok(()) => cases.push(CaseResult {
                name: name.to_string(),
                passed: true,
                skipped: false,
                duration_ms,
                error: None,
            }),
            Err(err) => {
                cases.push(CaseResult {
                    name: name.to_string(),
                    passed: false,
                    skipped: false,
                    duration_ms,
                    error: Some(err),
                });
                if config.fail_fast || critical {
                    halted = true;
                }
            }
        }
    }

    let passed = cases.iter().filter(|c| c.passed).count();
    let failed = cases.iter().filter(|c| !c.passed && !c.skipped).count();
    let skipped = cases.iter().filter(|c| c.skipped).count();

    Ok(SuiteReport {
        hub_url: config.hub_url.clone(),
        api_prefix: config.api_prefix.clone(),
        passed,
        failed,
        skipped,
        cases,
    })
}

// ---------------------------------------------------------------------------
// Wire DTOs
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LimitsResponse {
    protocol_version: u32,
    max_bytes: usize,
}

#[derive(Deserialize)]
struct ProjectRow {
    id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoResponse {
    id: i64,
    sets: Vec<RepoSetRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoSetRow {
    dit_set_id: String,
    session_id: i64,
    #[serde(default)]
    branches: Vec<RepoBranchRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoBranchRow {
    name: String,
    #[serde(default)]
    head_commit_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdoptSetResponse {
    dit_set_id: String,
    session_id: i64,
}

#[derive(Deserialize)]
struct MissingResponse {
    missing: Vec<ObjectId>,
    #[serde(default)]
    claimed: Vec<ObjectId>,
}

#[derive(Deserialize)]
struct UploadedResponse {
    stored: usize,
    known: usize,
}

#[derive(Deserialize)]
struct SavesPushedResponse {
    saved: usize,
}

#[derive(Deserialize)]
struct SegmentsPushedResponse {
    recorded: usize,
}

#[derive(Deserialize)]
struct CommitsPushedResponse {
    inserted: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionBranchRow {
    name: String,
    head_commit_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenamedBranchResponse {
    name: String,
    head_commit_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionCommitRow {
    id: i64,
    hash: String,
    #[serde(default)]
    parent_hash: Option<String>,
    #[serde(default)]
    merge_parent_hash: Option<String>,
    #[serde(default)]
    save_hash: Option<String>,
    branch: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitRecordResponse {
    id: i64,
    hash: String,
    #[serde(default)]
    parent_hash: Option<String>,
    #[serde(default)]
    merge_parent_hash: Option<String>,
    #[serde(default)]
    save_hash: Option<String>,
    branch: String,
    #[serde(default)]
    dit_set_id: Option<String>,
    repo_id: i64,
    session_id: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PushSaveItem<'a> {
    hash: ObjectId,
    xml_hash: Option<&'a str>,
    tree: Option<ObjectId>,
    side: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<ObjectId>,
    file_updated_at: i64,
    machine_name: &'a str,
    meta: Option<&'a SetMeta>,
    view_only: bool,
    unreadable: bool,
    samples: &'a [SampleRef],
}

impl<'a> PushSaveItem<'a> {
    fn from_bundle(bundle: &'a BuiltCommitBundle) -> Self {
        Self {
            hash: bundle.save_obj.id,
            xml_hash: bundle.save.xml_hash.as_deref(),
            tree: bundle.save.tree,
            side: bundle.save.side,
            raw: bundle.save.raw,
            file_updated_at: bundle.save.file_updated_at,
            machine_name: &bundle.save.machine,
            meta: bundle.save.meta.as_ref(),
            view_only: bundle.save.view_only,
            unreadable: bundle.save.unreadable,
            samples: &bundle.save.samples,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PushSavesBody<'a> {
    dit_set_id: &'a str,
    branch: &'a str,
    saves: Vec<PushSaveItem<'a>>,
}

#[derive(Serialize)]
struct CommitSaveBody {
    hash: ObjectId,
    objects: Vec<ObjectId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PushCommitItem<'a> {
    hash: ObjectId,
    save_hash: ObjectId,
    parent_hash: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_parent_hash: Option<ObjectId>,
    message: &'a str,
    kind: CommitKind,
    committed_at: i64,
    machine_name: &'a str,
    saves: Vec<CommitSaveBody>,
    sample_objects: Vec<ObjectId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lineage_objects: Vec<ObjectId>,
}

impl<'a> PushCommitItem<'a> {
    fn from_bundle(bundle: &'a BuiltCommitBundle, include_lineage: bool) -> Self {
        let lineage_objects = if include_lineage {
            vec![bundle.save_obj.id, bundle.commit_obj.id]
        } else {
            Vec::new()
        };
        Self {
            hash: bundle.commit_obj.id,
            save_hash: bundle.save_obj.id,
            parent_hash: bundle.commit.parent,
            merge_parent_hash: bundle.commit.merge_parent,
            message: &bundle.commit.message,
            kind: bundle.commit.kind,
            committed_at: bundle.commit.at,
            machine_name: &bundle.save.machine,
            saves: vec![CommitSaveBody {
                hash: bundle.save_obj.id,
                objects: bundle.content_ids(),
            }],
            sample_objects: Vec::new(),
            lineage_objects,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PushCommitsBody<'a> {
    dit_set_id: &'a str,
    branch: &'a str,
    commits: Vec<PushCommitItem<'a>>,
}

// ---------------------------------------------------------------------------
// Test cases
// ---------------------------------------------------------------------------

fn case_auth_unauthenticated(ctx: &mut Context) -> Result<(), String> {
    let probe = match ctx.repo_id {
        Some(id) => format!("/repos/{id}"),
        None => "/limits".to_string(),
    };
    let resp = ctx.client.get_unauthenticated(&probe)?;
    if resp.status != 401 {
        return Err(format!(
            "unauthenticated GET {probe} answered HTTP {}, expected 401: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    let _ = resp.error_envelope()?;
    Ok(())
}

fn case_auth_bearer(ctx: &mut Context) -> Result<(), String> {
    let resp = ctx.client.get("/limits")?;
    if resp.status != 200 {
        return Err(format!(
            "GET /limits answered HTTP {}, expected 200: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    let limits: LimitsResponse = resp.json()?;
    if limits.protocol_version != 1 {
        return Err(format!(
            "GET /limits returned protocolVersion={}, expected 1",
            limits.protocol_version
        ));
    }
    if limits.max_bytes == 0 {
        return Err("GET /limits returned maxBytes == 0".to_string());
    }
    ctx.max_upload_bytes = limits.max_bytes;

    // Unsupported X-Dit-Protocol-Version must be refused with 426 (or 400)
    // and code `unsupported_protocol_version`.
    let bad_ver = ctx.client.get_with_protocol_version("/limits", "999")?;
    if bad_ver.status != 426 && bad_ver.status != 400 {
        return Err(format!(
            "GET /limits with X-Dit-Protocol-Version: 999 answered HTTP {}, expected 426 or 400: {}",
            bad_ver.status,
            bad_ver.body_preview()
        ));
    }
    let env = bad_ver.error_envelope()?;
    if env.code.as_deref() != Some("unsupported_protocol_version") {
        return Err(format!(
            "unsupported protocol version returned code={:?}, expected Some(\"unsupported_protocol_version\")",
            env.code
        ));
    }
    Ok(())
}

fn case_repo_bootstrap(ctx: &mut Context) -> Result<(), String> {
    let repo_id = match ctx.repo_id {
        Some(id) => id,
        None => {
            let project_id = match ctx.project_id {
                Some(id) => id,
                None => resolve_or_create_project(&ctx.client)?,
            };
            ctx.project_id = Some(project_id);

            #[derive(Serialize)]
            struct CreateRepo<'a> {
                name: &'a str,
            }
            let repo_name = format!("dit-conformance-{}", &ctx.set_id[..8]);
            let resp = ctx.client.post_host_json(
                &format!("/projects/{project_id}/repos"),
                &CreateRepo { name: &repo_name },
            )?;
            if resp.status != 200 && resp.status != 201 {
                return Err(format!(
                    "POST /projects/{project_id}/repos answered HTTP {}, expected 200/201: {}",
                    resp.status,
                    resp.body_preview()
                ));
            }
            let created: RepoResponse = resp.json()?;
            ctx.repo_id = Some(created.id);
            created.id
        }
    };

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct AdoptBody<'a> {
        dit_set_id: &'a str,
        file_name: &'a str,
        quiet: bool,
    }
    let adopt_body = AdoptBody {
        dit_set_id: &ctx.set_id,
        file_name: &ctx.set_file_name,
        quiet: true,
    };
    let first = ctx
        .client
        .post_json(&format!("/repos/{repo_id}/sets"), &adopt_body)?;
    if first.status != 200 && first.status != 201 {
        return Err(format!(
            "POST /repos/{repo_id}/sets answered HTTP {}, expected 200/201: {}",
            first.status,
            first.body_preview()
        ));
    }
    let adopted: AdoptSetResponse = first.json()?;
    if adopted.dit_set_id != ctx.set_id {
        return Err(format!(
            "adopted ditSetId mismatch: expected {}, got {}",
            ctx.set_id, adopted.dit_set_id
        ));
    }

    // Re-adopting the same set must be idempotent (HTTP 200, same sessionId).
    let replay = ctx
        .client
        .post_json(&format!("/repos/{repo_id}/sets"), &adopt_body)?;
    if replay.status != 200 {
        return Err(format!(
            "idempotent POST /repos/{repo_id}/sets answered HTTP {}, expected 200: {}",
            replay.status,
            replay.body_preview()
        ));
    }
    let replayed: AdoptSetResponse = replay.json()?;
    if replayed.session_id != adopted.session_id {
        return Err(format!(
            "idempotent adopt returned sessionId {}, expected {}",
            replayed.session_id, adopted.session_id
        ));
    }
    ctx.session_id = Some(adopted.session_id);

    // GET /repos/:id must expose the adopted set.
    let get_resp = ctx.client.get(&format!("/repos/{repo_id}"))?;
    if get_resp.status != 200 {
        return Err(format!(
            "GET /repos/{repo_id} answered HTTP {}, expected 200: {}",
            get_resp.status,
            get_resp.body_preview()
        ));
    }
    let repo: RepoResponse = get_resp.json()?;
    if repo.id != repo_id {
        return Err(format!(
            "GET /repos/{repo_id} returned mismatched id {}",
            repo.id
        ));
    }
    if !repo
        .sets
        .iter()
        .any(|s| s.dit_set_id == ctx.set_id && s.session_id == adopted.session_id)
    {
        return Err(format!(
            "GET /repos/{repo_id} did not list adopted set {} (session {})",
            ctx.set_id, adopted.session_id
        ));
    }
    Ok(())
}

fn resolve_or_create_project(client: &HubClient) -> Result<i64, String> {
    let resp = client.get_host("/me/projects")?;
    if resp.status != 200 {
        return Err(format!(
            "GET /me/projects answered HTTP {} (pass --repo-id or --project-id to skip project discovery): {}",
            resp.status,
            resp.body_preview()
        ));
    }
    let projects: Vec<ProjectRow> = resp.json()?;
    if let Some(first) = projects.first() {
        return Ok(first.id);
    }

    #[derive(Serialize)]
    struct CreateProject<'a> {
        name: &'a str,
        links: Vec<String>,
    }
    let created_resp = client.post_host_json(
        "/projects",
        &CreateProject {
            name: "dit Conformance Project",
            links: Vec::new(),
        },
    )?;
    if created_resp.status != 200 && created_resp.status != 201 {
        return Err(format!(
            "account has no projects and POST /projects answered HTTP {}: {}",
            created_resp.status,
            created_resp.body_preview()
        ));
    }
    let created: ProjectRow = created_resp.json()?;
    Ok(created.id)
}

fn case_negotiate_initial(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let objs = ctx.commit1.all_objects();
    let expected_unique: Vec<ObjectId> = objs.iter().map(|o| o.id).collect();
    // Send duplicates to verify deduplication and first-seen order preservation.
    let mut with_dups = expected_unique.clone();
    with_dups.push(expected_unique[0]);
    with_dups.push(*expected_unique.last().expect("non-empty"));

    let missing = ask_missing(&ctx.client, repo_id, &with_dups)?;
    if missing.missing != expected_unique {
        return Err(format!(
            "objects/missing mismatch: expected {} ordered hashes, got {} missing and {} claimed",
            expected_unique.len(),
            missing.missing.len(),
            missing.claimed.len()
        ));
    }
    if !missing.claimed.is_empty() {
        return Err(format!(
            "objects/missing unexpectedly claimed {} fresh random objects",
            missing.claimed.len()
        ));
    }
    Ok(())
}

fn case_pack_upload_idempotent(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let objs = ctx.commit1.all_objects();
    let ids: Vec<ObjectId> = objs.iter().map(|o| o.id).collect();
    let pack = encode_pack(&objs);

    let first = upload_pack(&ctx.client, repo_id, &pack)?;
    if first.stored + first.known != objs.len() {
        return Err(format!(
            "first pack upload accounted for {} objects (stored={}, known={}), expected {}",
            first.stored + first.known,
            first.stored,
            first.known,
            objs.len()
        ));
    }

    // Re-uploading the identical pack must report stored=0, known=objs.len().
    let second = upload_pack(&ctx.client, repo_id, &pack)?;
    if second.stored != 0 || second.known != objs.len() {
        return Err(format!(
            "re-uploaded pack answered stored={}, known={}, expected stored=0, known={}",
            second.stored,
            second.known,
            objs.len()
        ));
    }

    // Negotiating again must report zero missing and zero claimed.
    let after = ask_missing(&ctx.client, repo_id, &ids)?;
    if !after.missing.is_empty() || !after.claimed.is_empty() {
        return Err(format!(
            "objects/missing after upload still had {} missing and {} claimed",
            after.missing.len(),
            after.claimed.len()
        ));
    }

    // Empty pack must be accepted with stored=0, known=0.
    let empty = upload_pack(&ctx.client, repo_id, &[])?;
    if empty.stored != 0 || empty.known != 0 {
        return Err(format!(
            "empty pack answered stored={}, known={}, expected 0/0",
            empty.stored, empty.known
        ));
    }
    Ok(())
}

fn case_pack_validation_errors(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let path = format!("/repos/{repo_id}/objects");
    let honest = BuiltObject::new(ObjectKind::Blob, b"honest-payload".to_vec())?;
    let other = BuiltObject::new(ObjectKind::Blob, b"different-payload".to_vec())?;

    // 1. Hash mismatch: honest's ID with other's compressed frame.
    let bad_hash = encode_raw_record(&honest.id, ObjectKind::Blob.as_byte(), &other.frame);
    expect_status_with_envelope(
        ctx.client.post_bytes(&path, &bad_hash)?,
        400,
        "hash mismatch pack",
    )?;

    // 2. Kind mismatch: header says Tree (3), frame decompresses with Blob (1).
    let bad_kind = encode_raw_record(&honest.id, ObjectKind::Tree.as_byte(), &honest.frame);
    expect_status_with_envelope(
        ctx.client.post_bytes(&path, &bad_kind)?,
        400,
        "kind mismatch pack",
    )?;

    // 3. Unknown object kind byte (99).
    let unknown_kind = encode_raw_record(&honest.id, 99, &honest.frame);
    expect_status_with_envelope(
        ctx.client.post_bytes(&path, &unknown_kind)?,
        400,
        "unknown kind pack",
    )?;

    // 4. Truncated record (cut inside header).
    let valid_record = honest.encode_record();
    expect_status_with_envelope(
        ctx.client.post_bytes(&path, &valid_record[..12])?,
        400,
        "truncated header pack",
    )?;

    // 5. Truncated frame.
    expect_status_with_envelope(
        ctx.client
            .post_bytes(&path, &valid_record[..valid_record.len() - 2])?,
        400,
        "truncated frame pack",
    )?;

    Ok(())
}

fn case_push_saves_and_commits(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;

    // Push commit 1's save and commit (commit 1's objects are already uploaded).
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.commit1)?;
    let inserted1 = push_commit_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.commit1, true)?;
    if inserted1 != (201, 1) {
        return Err(format!(
            "first commit push returned status={} inserted={}, expected 201/1",
            inserted1.0, inserted1.1
        ));
    }

    // Replaying commit 1 must answer 200 with inserted=0.
    let replay1 = push_commit_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.commit1, true)?;
    if replay1 != (200, 0) {
        return Err(format!(
            "idempotent commit replay returned status={} inserted={}, expected 200/0",
            replay1.0, replay1.1
        ));
    }

    // Upload commit 2's missing objects, push save 2, push commit 2 (fast-forward).
    upload_missing_bundle(&ctx.client, repo_id, &ctx.commit2)?;
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.commit2)?;
    let inserted2 = push_commit_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.commit2, true)?;
    if inserted2 != (201, 1) {
        return Err(format!(
            "second commit push returned status={} inserted={}, expected 201/1",
            inserted2.0, inserted2.1
        ));
    }

    // Push time segment and extend it idempotently.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Seg<'a> {
        branch: &'a str,
        machine_name: &'a str,
        started_at: i64,
        ended_at: i64,
        source: &'a str,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SegBody<'a> {
        dit_set_id: &'a str,
        segments: Vec<Seg<'a>>,
    }
    for ended_at in [ctx.base_ms + 1_500, ctx.base_ms + 2_500] {
        let resp = ctx.client.post_json(
            &format!("/repos/{repo_id}/segments"),
            &SegBody {
                dit_set_id: &ctx.set_id,
                segments: vec![Seg {
                    branch: "main",
                    machine_name: ctx.client.machine_name(),
                    started_at: ctx.base_ms + 500,
                    ended_at,
                    source: "script",
                }],
            },
        )?;
        if resp.status != 200 {
            return Err(format!(
                "POST /repos/{repo_id}/segments answered HTTP {}, expected 200: {}",
                resp.status,
                resp.body_preview()
            ));
        }
        let body: SegmentsPushedResponse = resp.json()?;
        if body.recorded != 1 {
            return Err(format!(
                "POST /repos/{repo_id}/segments returned recorded={}, expected 1",
                body.recorded
            ));
        }
    }

    Ok(())
}

fn case_commit_error_semantics(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let commits_path = format!("/repos/{repo_id}/commits");

    // 1. Non-fast-forward: parentHash points to commit1 instead of current head commit2.
    let stale_commit = build_document_commit(&DocumentCommitSpec {
        set_id: &ctx.set_id,
        branch: "main",
        parent: Some(ctx.commit1.commit_obj.id),
        merge_parent: None,
        tempo: "130",
        message: "Stale non-fast-forward commit",
        machine: ctx.client.machine_name(),
        file_updated_at: ctx.base_ms + 9_000,
        committed_at: ctx.base_ms + 9_100,
        chunk_seed: 0x9001,
    })?;
    let resp = ctx.client.post_json(
        &commits_path,
        &PushCommitsBody {
            dit_set_id: &ctx.set_id,
            branch: "main",
            commits: vec![PushCommitItem::from_bundle(&stale_commit, false)],
        },
    )?;
    expect_status_with_envelope(resp, 409, "non-fast-forward commit")?;

    // 2. Commit referencing an unrecorded save hash -> 409.
    let unrecorded_save_commit = build_document_commit(&DocumentCommitSpec {
        set_id: &ctx.set_id,
        branch: "main",
        parent: Some(ctx.commit2.commit_obj.id),
        merge_parent: None,
        tempo: "131",
        message: "Missing save commit",
        machine: ctx.client.machine_name(),
        file_updated_at: ctx.base_ms + 9_200,
        committed_at: ctx.base_ms + 9_300,
        chunk_seed: 0x9002,
    })?;
    let resp = ctx.client.post_json(
        &commits_path,
        &PushCommitsBody {
            dit_set_id: &ctx.set_id,
            branch: "main",
            commits: vec![PushCommitItem::from_bundle(&unrecorded_save_commit, false)],
        },
    )?;
    expect_status_with_envelope(resp, 409, "commit with unrecorded save")?;

    // 3. Commit whose save is recorded, but objects were NOT uploaded -> 409.
    let unheld_obj_commit = build_document_commit(&DocumentCommitSpec {
        set_id: &ctx.set_id,
        branch: "err-unheld-obj",
        parent: Some(ctx.commit1.commit_obj.id),
        merge_parent: None,
        tempo: "132",
        message: "Unheld objects commit",
        machine: ctx.client.machine_name(),
        file_updated_at: ctx.base_ms + 9_400,
        committed_at: ctx.base_ms + 9_500,
        chunk_seed: 0x9003,
    })?;
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &unheld_obj_commit)?;
    let resp = ctx.client.post_json(
        &commits_path,
        &PushCommitsBody {
            dit_set_id: &ctx.set_id,
            branch: "err-unheld-obj",
            commits: vec![PushCommitItem::from_bundle(&unheld_obj_commit, false)],
        },
    )?;
    expect_status_with_envelope(resp, 409, "commit with unheld objects")?;
    // Clean up temporary error-test branch.
    let _ = ctx.client.delete(&format!(
        "/repos/{repo_id}/sets/{}/branches/err-unheld-obj",
        encode_uri_component(&ctx.set_id)
    ));

    // 4. Replay commit 1 naming an unheld lineage object -> 400 `lineage_not_held`.
    let bogus_lineage = ObjectId::of(ObjectKind::Commit, b"never-uploaded-lineage-object");
    let mut item = PushCommitItem::from_bundle(&ctx.commit1, false);
    item.lineage_objects = vec![bogus_lineage];
    let resp = ctx.client.post_json(
        &commits_path,
        &PushCommitsBody {
            dit_set_id: &ctx.set_id,
            branch: "main",
            commits: vec![item],
        },
    )?;
    let env = expect_status_with_envelope(resp, 400, "unheld lineageObjects")?;
    if env.code.as_deref() != Some("lineage_not_held") {
        return Err(format!(
            "unheld lineageObjects returned code={:?}, expected Some(\"lineage_not_held\")",
            env.code
        ));
    }
    let listed = extract_detail_hashes(env.details.as_ref())?;
    if !listed.contains(&bogus_lineage) {
        return Err(format!(
            "lineage_not_held details.hashes did not contain {bogus_lineage}"
        ));
    }

    Ok(())
}

fn case_fetch_round_trip_and_missing(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let fetch_path = format!("/repos/{repo_id}/objects/fetch");

    let all_c1 = ctx.commit1.all_objects();
    let expected_ids: Vec<ObjectId> = all_c1.iter().map(|o| o.id).collect();
    // Include a duplicate hash in the request to confirm deduplication in order.
    let mut asked = expected_ids.clone();
    asked.push(expected_ids[0]);

    let fetched = fetch_objects(&ctx.client, repo_id, &asked, &expected_ids)?;
    let by_id: HashMap<ObjectId, (ObjectKind, Vec<u8>)> = fetched
        .into_iter()
        .map(|obj| (obj.id, (obj.kind, obj.body)))
        .collect();

    // Verify every object's body matches byte-for-byte.
    for original in &all_c1 {
        let (kind, body) = by_id
            .get(&original.id)
            .ok_or_else(|| format!("missing fetched object {}", original.id))?;
        if *kind != original.kind || *body != original.body {
            return Err(format!(
                "fetched object {} content mismatch (kind {:?} vs {:?})",
                original.id, kind, original.kind
            ));
        }
    }

    // Verify the chunked leaf reassembles identically to original bytes.
    let chunked_id = ctx.commit1.chunked_leaf_id.expect("chunked leaf");
    let expected_chunked = ctx
        .commit1
        .chunked_leaf_bytes
        .as_ref()
        .expect("chunked bytes");
    let reassembled = reassemble_leaf(&by_id, &chunked_id)?;
    if reassembled != *expected_chunked {
        return Err("reassembled chunked leaf bytes did not match original".to_string());
    }

    // Requesting a mix of held + unknown hashes must answer 409 `objects_missing`
    // listing only the unknown hash in `details.hashes`.
    let missing_hash = ObjectId::of(ObjectKind::Blob, b"definitely-absent-object-conformance");
    #[derive(Serialize)]
    struct FetchBody<'a> {
        hashes: &'a [ObjectId],
    }
    let resp = ctx.client.post_json(
        &fetch_path,
        &FetchBody {
            hashes: &[expected_ids[0], missing_hash],
        },
    )?;
    let env = expect_status_with_envelope(resp, 409, "objects/fetch with missing hash")?;
    if env.code.as_deref() != Some("objects_missing") {
        return Err(format!(
            "objects/fetch missing returned code={:?}, expected Some(\"objects_missing\")",
            env.code
        ));
    }
    let missing_listed = extract_detail_hashes(env.details.as_ref())?;
    if missing_listed != vec![missing_hash] {
        return Err(format!(
            "objects_missing details.hashes was {missing_listed:?}, expected [{missing_hash}]"
        ));
    }

    Ok(())
}

fn case_branches_lifecycle(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let set_seg = encode_uri_component(&ctx.set_id);

    // 1. Push forked branch `alt-mix` starting from commit 1.
    upload_missing_bundle(&ctx.client, repo_id, &ctx.alt_commit)?;
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.alt_commit)?;
    let inserted_alt =
        push_commit_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.alt_commit, true)?;
    if inserted_alt != (201, 1) {
        return Err(format!(
            "forked branch commit returned status={} inserted={}, expected 201/1",
            inserted_alt.0, inserted_alt.1
        ));
    }

    // 2. Push 2-parent merge commit on `main` merging `alt-mix` into `commit2`.
    upload_missing_bundle(&ctx.client, repo_id, &ctx.merge_commit)?;
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.merge_commit)?;
    let inserted_merge =
        push_commit_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.merge_commit, true)?;
    if inserted_merge != (201, 1) {
        return Err(format!(
            "merge commit returned status={} inserted={}, expected 201/1",
            inserted_merge.0, inserted_merge.1
        ));
    }

    // 3. Verify GET /repos/:id/sets/:setId/branches lists both active branches.
    let branches_resp = ctx
        .client
        .get(&format!("/repos/{repo_id}/sets/{set_seg}/branches"))?;
    if branches_resp.status != 200 {
        return Err(format!(
            "GET /repos/{repo_id}/sets/{set_seg}/branches answered HTTP {}, expected 200: {}",
            branches_resp.status,
            branches_resp.body_preview()
        ));
    }
    let branches: Vec<SessionBranchRow> = branches_resp.json()?;
    let main_branch = branches
        .iter()
        .find(|b| b.name == "main")
        .ok_or_else(|| "branch `main` missing from session branches".to_string())?;
    if main_branch.head_commit_hash.as_deref() != Some(&ctx.merge_commit.commit_obj.id.to_string())
    {
        return Err(format!(
            "`main` headCommitHash was {:?}, expected {}",
            main_branch.head_commit_hash, ctx.merge_commit.commit_obj.id
        ));
    }
    let alt_branch = branches
        .iter()
        .find(|b| b.name == "alt-mix")
        .ok_or_else(|| "branch `alt-mix` missing from session branches".to_string())?;
    if alt_branch.head_commit_hash.as_deref() != Some(&ctx.alt_commit.commit_obj.id.to_string()) {
        return Err(format!(
            "`alt-mix` headCommitHash was {:?}, expected {}",
            alt_branch.head_commit_hash, ctx.alt_commit.commit_obj.id
        ));
    }

    // 4. Rename `alt-mix` -> `alt-renamed`.
    #[derive(Serialize)]
    struct RenameBody<'a> {
        name: &'a str,
    }
    let rename_resp = ctx.client.patch_json(
        &format!("/repos/{repo_id}/sets/{set_seg}/branches/alt-mix"),
        &RenameBody {
            name: "alt-renamed",
        },
    )?;
    if rename_resp.status != 200 {
        return Err(format!(
            "PATCH rename branch answered HTTP {}, expected 200: {}",
            rename_resp.status,
            rename_resp.body_preview()
        ));
    }
    let renamed: RenamedBranchResponse = rename_resp.json()?;
    if renamed.name != "alt-renamed"
        || renamed.head_commit_hash.as_deref() != Some(&ctx.alt_commit.commit_obj.id.to_string())
    {
        return Err(format!(
            "renamed branch response unexpected: name={}, head={:?}",
            renamed.name, renamed.head_commit_hash
        ));
    }

    // 5. Negative branch rules: renaming/deleting `main` -> 400, invalid name -> 400,
    //    case-insensitive collision -> 409.
    expect_status_with_envelope(
        ctx.client.patch_json(
            &format!("/repos/{repo_id}/sets/{set_seg}/branches/main"),
            &RenameBody { name: "not-main" },
        )?,
        400,
        "rename main branch",
    )?;
    expect_status_with_envelope(
        ctx.client
            .delete(&format!("/repos/{repo_id}/sets/{set_seg}/branches/main"))?,
        400,
        "delete main branch",
    )?;
    expect_status_with_envelope(
        ctx.client.patch_json(
            &format!("/repos/{repo_id}/sets/{set_seg}/branches/alt-renamed"),
            &RenameBody { name: "MAIN" },
        )?,
        400,
        "rename branch to MAIN",
    )?;
    expect_status_with_envelope(
        ctx.client.patch_json(
            &format!("/repos/{repo_id}/sets/{set_seg}/branches/alt-renamed"),
            &RenameBody { name: ".bad-name" },
        )?,
        400,
        "rename branch to invalid name",
    )?;

    // Create a sibling branch via saves to verify case-insensitive 409 rename collision.
    let sibling_save = build_document_commit(&DocumentCommitSpec {
        set_id: &ctx.set_id,
        branch: "collision-target",
        parent: Some(ctx.commit1.commit_obj.id),
        merge_parent: None,
        tempo: "122",
        message: "Collision check",
        machine: ctx.client.machine_name(),
        file_updated_at: ctx.base_ms + 8_500,
        committed_at: ctx.base_ms + 8_600,
        chunk_seed: 0x8500,
    })?;
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &sibling_save)?;
    expect_status_with_envelope(
        ctx.client.patch_json(
            &format!("/repos/{repo_id}/sets/{set_seg}/branches/alt-renamed"),
            &RenameBody {
                name: "COLLISION-TARGET",
            },
        )?,
        409,
        "case-insensitive branch rename collision",
    )?;

    // 6. Soft-delete `alt-renamed` and `collision-target` -> 204.
    for branch_name in ["alt-renamed", "collision-target"] {
        let del = ctx.client.delete(&format!(
            "/repos/{repo_id}/sets/{set_seg}/branches/{branch_name}"
        ))?;
        if del.status != 204 {
            return Err(format!(
                "DELETE branch `{branch_name}` answered HTTP {}, expected 204: {}",
                del.status,
                del.body_preview()
            ));
        }
    }

    // Deleting an already-deleted branch must answer 404.
    expect_status_with_envelope(
        ctx.client.delete(&format!(
            "/repos/{repo_id}/sets/{set_seg}/branches/alt-renamed"
        ))?,
        404,
        "delete already-deleted branch",
    )?;

    // Verify GET /repos/:id no longer lists `alt-renamed` under active branches
    // and reports the merge commit as `main`'s headCommitHash.
    let repo: RepoResponse = ctx.client.get(&format!("/repos/{repo_id}"))?.json()?;
    let set_row = repo
        .sets
        .iter()
        .find(|s| s.dit_set_id == ctx.set_id)
        .ok_or_else(|| format!("set {} disappeared from GET /repos/{repo_id}", ctx.set_id))?;
    if set_row.branches.iter().any(|b| b.name == "alt-renamed") {
        return Err("deleted branch `alt-renamed` still listed as active".to_string());
    }
    let repo_main = set_row
        .branches
        .iter()
        .find(|b| b.name == "main")
        .ok_or_else(|| "branch `main` missing from GET /repos/:id set branches".to_string())?;
    if repo_main.head_commit_hash.as_deref() != Some(&ctx.merge_commit.commit_obj.id.to_string()) {
        return Err(format!(
            "GET /repos/:id `main` headCommitHash was {:?}, expected {}",
            repo_main.head_commit_hash, ctx.merge_commit.commit_obj.id
        ));
    }

    Ok(())
}

fn case_restore_layered_fetch(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    let session_id = ctx.session_id()?;
    let set_seg = encode_uri_component(&ctx.set_id);

    // 1. Discover commit IDs and DAG ancestry from GET /repos/:id/sets/:setId/commits.
    let list_resp = ctx.client.get(&format!(
        "/repos/{repo_id}/sets/{set_seg}/commits?limit=500"
    ))?;
    if list_resp.status != 200 {
        return Err(format!(
            "GET /repos/{repo_id}/sets/{set_seg}/commits answered HTTP {}, expected 200: {}",
            list_resp.status,
            list_resp.body_preview()
        ));
    }
    let rows: Vec<SessionCommitRow> = list_resp.json()?;
    let merge_hash_str = ctx.merge_commit.commit_obj.id.to_string();
    let merge_row = rows
        .iter()
        .find(|r| r.hash == merge_hash_str)
        .ok_or_else(|| format!("merge commit {merge_hash_str} missing from set commits"))?;
    if merge_row.parent_hash.as_deref() != Some(&ctx.commit2.commit_obj.id.to_string())
        || merge_row.merge_parent_hash.as_deref() != Some(&ctx.alt_commit.commit_obj.id.to_string())
        || merge_row.branch != "main"
    {
        return Err(format!(
            "GET /repos/{repo_id}/sets/{set_seg}/commits merge row had parent={:?} mergeParent={:?} branch={}",
            merge_row.parent_hash, merge_row.merge_parent_hash, merge_row.branch
        ));
    }

    // 2. Verify GET /commits/:id returns complete restore metadata.
    let commit_resp = ctx.client.get(&format!("/commits/{}", merge_row.id))?;
    if commit_resp.status != 200 {
        return Err(format!(
            "GET /commits/{} answered HTTP {}, expected 200: {}",
            merge_row.id,
            commit_resp.status,
            commit_resp.body_preview()
        ));
    }
    let record: CommitRecordResponse = commit_resp.json()?;
    if record.id != merge_row.id
        || record.hash != merge_hash_str
        || record.parent_hash.as_deref() != Some(&ctx.commit2.commit_obj.id.to_string())
        || record.merge_parent_hash.as_deref() != Some(&ctx.alt_commit.commit_obj.id.to_string())
        || record.save_hash.as_deref() != Some(&ctx.merge_commit.save_obj.id.to_string())
        || record.dit_set_id.as_deref() != Some(&ctx.set_id)
        || record.repo_id != repo_id
        || record.session_id != session_id
        || record.branch != "main"
    {
        return Err(format!(
            "GET /commits/{} fields did not match pushed merge commit",
            merge_row.id
        ));
    }

    // 3. Execute layered restore fetch starting from an empty local object map:
    //    Round 1: Commit + Save objects across the ancestor DAG (main + merge branch).
    let mut ancestry_ids = Vec::new();
    for row in &rows {
        if let Ok(cid) = row.hash.parse::<ObjectId>() {
            ancestry_ids.push(cid);
        }
        if let Some(sh) = row.save_hash.as_deref()
            && let Ok(sid) = sh.parse::<ObjectId>()
        {
            ancestry_ids.push(sid);
        }
    }
    // Also ensure alt_commit (whose branch was soft-deleted) is followed via mergeParentHash.
    ancestry_ids.push(ctx.alt_commit.commit_obj.id);
    ancestry_ids.push(ctx.alt_commit.save_obj.id);
    let round1_ids = dedup_ids(ancestry_ids);

    let mut store: HashMap<ObjectId, (ObjectKind, Vec<u8>)> = HashMap::new();
    for obj in fetch_objects(&ctx.client, repo_id, &round1_ids, &round1_ids)? {
        store.insert(obj.id, (obj.kind, obj.body));
    }

    // Verify fetched Commit JSON links match the expected merge DAG.
    let (ckind, cbody) = store
        .get(&ctx.merge_commit.commit_obj.id)
        .ok_or_else(|| "merge Commit object not fetched".to_string())?;
    if *ckind != ObjectKind::Commit {
        return Err(format!(
            "merge commit object had kind {ckind:?}, expected Commit"
        ));
    }
    let decoded_commit: Commit =
        serde_json::from_slice(cbody).map_err(|e| format!("parse fetched Commit JSON: {e}"))?;
    if decoded_commit.save != ctx.merge_commit.save_obj.id
        || decoded_commit.parent != Some(ctx.commit2.commit_obj.id)
        || decoded_commit.merge_parent != Some(ctx.alt_commit.commit_obj.id)
    {
        return Err("fetched Commit JSON parent/mergeParent/save links mismatched".to_string());
    }

    // Round 2: Decode the Save and fetch its Tree + side Blob.
    let (skind, sbody) = store
        .get(&decoded_commit.save)
        .ok_or_else(|| "merge Save object not fetched".to_string())?;
    if *skind != ObjectKind::Save {
        return Err(format!(
            "merge save object had kind {skind:?}, expected Save"
        ));
    }
    let decoded_save: Save =
        serde_json::from_slice(sbody).map_err(|e| format!("parse fetched Save JSON: {e}"))?;
    let (tree_id, side_id) = decoded_save
        .document()
        .ok_or_else(|| "fetched merge Save had no tree/side".to_string())?;
    let round2_ids = dedup_ids([*tree_id, *side_id]);
    for obj in fetch_objects(&ctx.client, repo_id, &round2_ids, &round2_ids)? {
        store.insert(obj.id, (obj.kind, obj.body));
    }

    // Round 3: Decode the Tree and fetch every leaf object.
    let (tkind, tbody) = store
        .get(tree_id)
        .ok_or_else(|| "tree object not fetched".to_string())?;
    if *tkind != ObjectKind::Tree {
        return Err(format!("tree object had kind {tkind:?}, expected Tree"));
    }
    let tree = decode_tree(tbody).map_err(|e| format!("decode fetched Tree: {e}"))?;
    let leaf_ids = dedup_ids(
        tree.parts
            .iter()
            .flat_map(|p| p.leaves.iter().map(|l| l.object)),
    );
    for obj in fetch_objects(&ctx.client, repo_id, &leaf_ids, &leaf_ids)? {
        store.insert(obj.id, (obj.kind, obj.body));
    }

    // Round 4: Fetch chunks of any Chunked leaf.
    let mut chunk_ids = Vec::new();
    for leaf_id in &leaf_ids {
        if let Some((ObjectKind::Chunked, body)) = store.get(leaf_id) {
            chunk_ids.extend(
                decode_chunked(body).map_err(|e| format!("decode Chunked leaf {leaf_id}: {e}"))?,
            );
        }
    }
    let round4_ids = dedup_ids(chunk_ids);
    if round4_ids.is_empty() {
        return Err("expected at least one Chunked leaf in merge commit tree".to_string());
    }
    for obj in fetch_objects(&ctx.client, repo_id, &round4_ids, &round4_ids)? {
        store.insert(obj.id, (obj.kind, obj.body));
    }

    // Reassemble the large Chunked leaf and verify side list JSON.
    let chunked_id = ctx.merge_commit.chunked_leaf_id.expect("chunked leaf");
    let expected_bytes = ctx
        .merge_commit
        .chunked_leaf_bytes
        .as_ref()
        .expect("chunked bytes");
    let restored_bytes = reassemble_leaf(&store, &chunked_id)?;
    if restored_bytes != *expected_bytes {
        return Err("restored chunked leaf bytes differed from pushed bytes".to_string());
    }
    let (_, side_body) = store.get(side_id).expect("side blob present");
    let side_list: Vec<String> =
        serde_json::from_slice(side_body).map_err(|e| format!("parse restored side list: {e}"))?;
    if side_list != vec!["101".to_string(), "202".to_string()] {
        return Err(format!("restored side list mismatch: {side_list:?}"));
    }

    Ok(())
}

fn case_raw_unreadable_save(ctx: &mut Context) -> Result<(), String> {
    let repo_id = ctx.repo_id()?;
    upload_missing_bundle(&ctx.client, repo_id, &ctx.raw_commit)?;
    push_save_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.raw_commit)?;
    let inserted = push_commit_bundle(&ctx.client, repo_id, &ctx.set_id, &ctx.raw_commit, true)?;
    if inserted != (201, 1) {
        return Err(format!(
            "raw save commit push returned status={} inserted={}, expected 201/1",
            inserted.0, inserted.1
        ));
    }

    let raw_id = ctx.raw_commit.save.raw.expect("raw leaf id");
    let fetched = fetch_objects(&ctx.client, repo_id, &[raw_id], &[raw_id])?;
    let expected = ctx.raw_commit.raw_bytes.as_ref().expect("raw bytes");
    if fetched[0].kind != ObjectKind::Blob || fetched[0].body != *expected {
        return Err("fetched raw unreadable leaf did not match uploaded bytes".to_string());
    }

    // Clean up temporary branch.
    let set_seg = encode_uri_component(&ctx.set_id);
    let del = ctx.client.delete(&format!(
        "/repos/{repo_id}/sets/{set_seg}/branches/raw-check"
    ))?;
    if del.status != 204 {
        return Err(format!(
            "cleanup DELETE raw-check branch answered HTTP {}, expected 204",
            del.status
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn ask_missing(
    client: &HubClient,
    repo_id: i64,
    hashes: &[ObjectId],
) -> Result<MissingResponse, String> {
    #[derive(Serialize)]
    struct Body<'a> {
        hashes: &'a [ObjectId],
    }
    let resp = client.post_json(
        &format!("/repos/{repo_id}/objects/missing"),
        &Body { hashes },
    )?;
    if resp.status != 200 {
        return Err(format!(
            "POST /repos/{repo_id}/objects/missing answered HTTP {}, expected 200: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    resp.json()
}

fn upload_pack(client: &HubClient, repo_id: i64, pack: &[u8]) -> Result<UploadedResponse, String> {
    let resp = client.post_bytes(&format!("/repos/{repo_id}/objects"), pack)?;
    if resp.status != 200 {
        return Err(format!(
            "POST /repos/{repo_id}/objects answered HTTP {}, expected 200: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    resp.json()
}

fn upload_missing_bundle(
    client: &HubClient,
    repo_id: i64,
    bundle: &BuiltCommitBundle,
) -> Result<(), String> {
    let all = bundle.all_objects();
    let ids: Vec<ObjectId> = all.iter().map(|o| o.id).collect();
    let held = ask_missing(client, repo_id, &ids)?;
    if held.missing.is_empty() {
        return Ok(());
    }
    let missing_set: HashSet<ObjectId> = held.missing.into_iter().collect();
    let to_upload: Vec<BuiltObject> = all
        .into_iter()
        .filter(|obj| missing_set.contains(&obj.id))
        .collect();
    let pack = encode_pack(&to_upload);
    let uploaded = upload_pack(client, repo_id, &pack)?;
    if uploaded.stored + uploaded.known != to_upload.len() {
        return Err(format!(
            "pack upload stored+known={} != {}",
            uploaded.stored + uploaded.known,
            to_upload.len()
        ));
    }
    Ok(())
}

fn push_save_bundle(
    client: &HubClient,
    repo_id: i64,
    set_id: &str,
    bundle: &BuiltCommitBundle,
) -> Result<(), String> {
    let resp = client.post_json(
        &format!("/repos/{repo_id}/saves"),
        &PushSavesBody {
            dit_set_id: set_id,
            branch: &bundle.save.branch,
            saves: vec![PushSaveItem::from_bundle(bundle)],
        },
    )?;
    if resp.status != 200 {
        return Err(format!(
            "POST /repos/{repo_id}/saves answered HTTP {}, expected 200: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    let body: SavesPushedResponse = resp.json()?;
    if body.saved != 1 {
        return Err(format!(
            "POST /repos/{repo_id}/saves returned saved={}, expected 1",
            body.saved
        ));
    }
    Ok(())
}

fn push_commit_bundle(
    client: &HubClient,
    repo_id: i64,
    set_id: &str,
    bundle: &BuiltCommitBundle,
    include_lineage: bool,
) -> Result<(u16, usize), String> {
    let resp = client.post_json(
        &format!("/repos/{repo_id}/commits"),
        &PushCommitsBody {
            dit_set_id: set_id,
            branch: &bundle.commit.branch,
            commits: vec![PushCommitItem::from_bundle(bundle, include_lineage)],
        },
    )?;
    if resp.status != 200 && resp.status != 201 {
        return Err(format!(
            "POST /repos/{repo_id}/commits answered HTTP {}, expected 200/201: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    let body: CommitsPushedResponse = resp.json()?;
    Ok((resp.status, body.inserted))
}

fn fetch_objects(
    client: &HubClient,
    repo_id: i64,
    asked: &[ObjectId],
    expected_order: &[ObjectId],
) -> Result<Vec<crate::pack::DecodedObject>, String> {
    #[derive(Serialize)]
    struct Body<'a> {
        hashes: &'a [ObjectId],
    }
    let resp = client.post_json(
        &format!("/repos/{repo_id}/objects/fetch"),
        &Body { hashes: asked },
    )?;
    if resp.status != 200 {
        return Err(format!(
            "POST /repos/{repo_id}/objects/fetch answered HTTP {}, expected 200: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    if let Some(ct) = &resp.content_type
        && !ct
            .to_ascii_lowercase()
            .starts_with("application/octet-stream")
    {
        return Err(format!(
            "objects/fetch answered Content-Type {ct:?}, expected application/octet-stream"
        ));
    }
    decode_and_verify_pack(&resp.body, expected_order)
}

fn expect_status_with_envelope(
    resp: crate::client::RawResponse,
    expected_status: u16,
    label: &str,
) -> Result<crate::client::ErrorEnvelope, String> {
    if resp.status != expected_status {
        return Err(format!(
            "{label}: answered HTTP {}, expected {expected_status}: {}",
            resp.status,
            resp.body_preview()
        ));
    }
    resp.error_envelope()
        .map_err(|err| format!("{label}: {err}"))
}

fn extract_detail_hashes(details: Option<&serde_json::Value>) -> Result<Vec<ObjectId>, String> {
    let arr = details
        .and_then(|d| d.get("hashes"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "error response missing `details.hashes` array".to_string())?;
    arr.iter()
        .map(|val| {
            val.as_str()
                .ok_or_else(|| format!("non-string hash in details.hashes: {val}"))?
                .parse::<ObjectId>()
                .map_err(|e| format!("invalid hash in details.hashes: {e}"))
        })
        .collect()
}
