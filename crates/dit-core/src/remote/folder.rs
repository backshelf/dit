//! [`FolderRemote`]: bare directory remote implementing Section 3 of `docs/protocol.md`.
//!
//! Layout:
//! ```text
//! <remote-root>/
//!   dit-remote.toml                     remote manifest (format = 1, daw, name, push_samples)
//!   lock                                advisory writer lock (empty file)
//!   sets.toml                           [sets] <set_id> = "<relative main path>"
//!   objects/<xx>/<64-hex>               content-addressed Store
//!   refs/sets/<set_id>/<branch>         "<64-hex commit id>\n"
//!   logs/<set_id>/<branch>              "<64-hex save id>\n" per line
//!   time/<set_id>/<machine_id>/<branch> JSONL time segments partitioned per machine
//! ```
//!
//! Works with local drives, NAS shares, or cloud-synced folders with zero HTTP or external
//! server involvement. All mutable files use atomic temp-file-then-rename under `lock`, and all objects
//! are flushed via `Store::batch().finish()` before any ref, log, or `sets.toml` update.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::backend::{
    CommitSelector, Remote as RemoteBackend, RemoteBranchInfo, RemoteCommitInfo, RemoteRepoInfo,
    RemoteSetInfo,
};
use super::fetch_objects::{FetchError, Object, read_pack_any};
use super::hub::{CommitItem, Held, Stored};
use super::pack::{LeafObjects, save_objects_cached};
use super::{RemoteError, is_machine_id};
use crate::repo::{
    Commit, LOCK_TIMEOUT, MAIN_BRANCH, PushSamples, RemoteBinding, RemoteTarget, Repo, RepoError,
    Save, Segment, acquire_lock, check_branch_name, check_set_id,
};
use crate::store::{ObjectId, ObjectKind, ObjectRead, Store};

/// Supported `format` integer in `dit-remote.toml`.
pub const FOLDER_REMOTE_FORMAT: u32 = 1;

const MANIFEST_FILE: &str = "dit-remote.toml";
const SETS_FILE: &str = "sets.toml";
const OBJECTS_DIR: &str = "objects";
const REFS_SETS_DIR: &str = "refs/sets";
const LOGS_DIR: &str = "logs";
const TIME_DIR: &str = "time";

/// Parsed contents of `<remote-root>/dit-remote.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderManifest {
    pub format: u32,
    pub daw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub push_samples: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RemoteSetsFile {
    #[serde(default)]
    sets: BTreeMap<String, String>,
}

/// Bare folder remote implementing [`RemoteBackend`].
pub struct FolderRemote {
    root: PathBuf,
    label: String,
    store: Store,
    machine_name: String,
    machine_id: String,
    lock_wait: Duration,
}

impl FolderRemote {
    /// Initializes a bare folder remote at `path` for `daw` (`format = 1`).
    ///
    /// Idempotent when `dit-remote.toml` already exists with matching `format` and `daw`.
    pub fn init(path: &Path, daw: &str, name: Option<&str>) -> Result<Self, RemoteError> {
        let daw = daw.trim();
        if daw.is_empty() {
            return Err(folder_err(path, "DAW id cannot be empty"));
        }
        fs::create_dir_all(path).map_err(|e| folder_err(path, e))?;
        let root = path.canonicalize().map_err(|e| folder_err(path, e))?;
        for sub in [OBJECTS_DIR, REFS_SETS_DIR, LOGS_DIR] {
            fs::create_dir_all(root.join(sub)).map_err(|e| folder_err(&root, e))?;
        }
        let _lock = acquire_lock(&root, LOCK_TIMEOUT).map_err(|e| folder_err(&root, e))?;
        let manifest_path = root.join(MANIFEST_FILE);
        if manifest_path.exists() {
            let existing = read_manifest(&root)?;
            if existing.daw != daw {
                return Err(folder_err(
                    &root,
                    format!(
                        "folder remote already initialized for DAW `{}`, not `{daw}`",
                        existing.daw
                    ),
                ));
            }
        } else {
            let manifest = FolderManifest {
                format: FOLDER_REMOTE_FORMAT,
                daw: daw.to_string(),
                name: name
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_string),
                push_samples: false,
            };
            write_manifest(&root, &manifest)?;
        }
        if !root.join(SETS_FILE).exists() {
            write_sets_file(&root, &RemoteSetsFile::default())?;
        }
        drop(_lock);
        Self::open(&root)
    }

    /// Opens an existing bare folder remote at `path`, refusing unknown `format` versions.
    pub fn open(path: &Path) -> Result<Self, RemoteError> {
        if !path.is_dir() {
            return Err(folder_err(path, "folder remote does not exist"));
        }
        let root = path.canonicalize().map_err(|e| folder_err(path, e))?;
        let _manifest = read_manifest(&root)?;
        let store = Store::open(root.join(OBJECTS_DIR)).map_err(|e| folder_err(&root, e))?;
        let machine_name = crate::machine::name(None);
        let machine_id = default_machine_id(&machine_name);
        let label = root.display().to_string();
        Ok(Self {
            root,
            label,
            store,
            machine_name,
            machine_id,
            lock_wait: LOCK_TIMEOUT,
        })
    }

    /// Sets the machine name recorded on pushed time segments.
    pub fn with_machine(mut self, machine: impl Into<String>) -> Self {
        let name = machine.into();
        if self.machine_id == default_machine_id(&self.machine_name) {
            self.machine_id = default_machine_id(&name);
        }
        self.machine_name = name;
        self
    }

    /// Sets the stable machine id used to partition `time/<set_id>/<machine_id>/<branch>`.
    /// If `machine_id` does not match `^[A-Za-z0-9_-]{16,64}$`, a deterministic valid id is
    /// derived from it so per-machine files never collide or escape `time/`.
    pub fn with_machine_id(mut self, machine_id: impl Into<String>) -> Self {
        let candidate = machine_id.into();
        self.machine_id = if is_machine_id(&candidate) {
            candidate
        } else {
            default_machine_id(&candidate)
        };
        self
    }

    /// Overrides how long writers wait for `<remote-root>/lock`.
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// Canonical path to the folder remote root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Underlying content-addressed object store (`<remote-root>/objects/`).
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Reads `<remote-root>/dit-remote.toml`.
    pub fn manifest(&self) -> Result<FolderManifest, RemoteError> {
        read_manifest(&self.root)
    }

    /// Reads the commit ref for `(set_id, branch)`, if present.
    pub fn read_ref(&self, set_id: &str, branch: &str) -> Result<Option<ObjectId>, RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        read_ref_unchecked(&self.root, set_id, branch)
    }

    /// Reads the save log for `(set_id, branch)`, if present.
    pub fn read_log(&self, set_id: &str, branch: &str) -> Result<Vec<ObjectId>, RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        read_log_unchecked(&self.root, set_id, branch)
    }

    /// Reads time segments recorded by `machine_id` for `(set_id, branch)`.
    pub fn read_segments(
        &self,
        set_id: &str,
        machine_id: &str,
        branch: &str,
    ) -> Result<Vec<Segment>, RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        if !is_machine_id(machine_id) {
            return Err(self.refused(400, None, format!("invalid machine id `{machine_id}`")));
        }
        read_segments_file(&self.time_path(set_id, machine_id, branch))
    }

    fn lock(&self) -> Result<crate::repo::RepoLock, RemoteError> {
        acquire_lock(&self.root, self.lock_wait).map_err(|e| folder_err(&self.root, e))
    }

    fn refused(&self, status: u16, code: Option<&str>, message: impl Into<String>) -> RemoteError {
        RemoteError::Refused {
            host: self.label.clone(),
            status,
            code: code.map(str::to_string),
            details: None,
            message: message.into(),
        }
    }

    fn ref_dir(&self, set_id: &str) -> PathBuf {
        self.root.join(REFS_SETS_DIR).join(set_id)
    }

    fn ref_path(&self, set_id: &str, branch: &str) -> PathBuf {
        self.ref_dir(set_id).join(branch)
    }

    fn log_path(&self, set_id: &str, branch: &str) -> PathBuf {
        self.root.join(LOGS_DIR).join(set_id).join(branch)
    }

    fn time_path(&self, set_id: &str, machine_id: &str, branch: &str) -> PathBuf {
        self.root
            .join(TIME_DIR)
            .join(set_id)
            .join(machine_id)
            .join(branch)
    }

    fn default_name(&self) -> String {
        let raw = self
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Project".to_string());
        raw.strip_suffix(".dit")
            .filter(|stem| !stem.is_empty())
            .unwrap_or(&raw)
            .to_string()
    }

    fn read_commit(&self, id: &ObjectId) -> Result<Commit, RemoteError> {
        let (kind, body) = self
            .store
            .get(id)
            .map_err(|e| folder_err(&self.root, format!("commit {id}: {e}")))?;
        if kind != ObjectKind::Commit {
            return Err(folder_err(
                &self.root,
                format!("object {id} is {kind:?}, expected Commit"),
            ));
        }
        serde_json::from_slice(&body)
            .map_err(|e| folder_err(&self.root, format!("commit {id}: {e}")))
    }

    /// Returns `true` when `ancestor` is reachable from `descendant` via `parent` and `merge_parent`
    /// links in `<remote-root>/objects/` (cycle-safe).
    fn is_ancestor(&self, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool, RemoteError> {
        if ancestor == descendant {
            return Ok(true);
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(*descendant);
        while let Some(id) = queue.pop_front() {
            if !visited.insert(id) {
                continue;
            }
            if id == *ancestor {
                return Ok(true);
            }
            if !self.store.contains(&id) {
                continue;
            }
            let commit = self.read_commit(&id)?;
            for parent in commit.parent.into_iter().chain(commit.merge_parent) {
                if !visited.contains(&parent) {
                    queue.push_back(parent);
                }
            }
        }
        Ok(false)
    }

    fn append_log_unlocked(
        &self,
        set_id: &str,
        branch: &str,
        ids: &[ObjectId],
    ) -> Result<(), RemoteError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut existing = read_log_unchecked(&self.root, set_id, branch)?;
        let mut seen: HashSet<ObjectId> = existing.iter().copied().collect();
        let mut changed = false;
        for &id in ids {
            if seen.insert(id) {
                existing.push(id);
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let mut out = String::with_capacity(existing.len() * 65);
        for id in existing {
            out.push_str(&id.to_string());
            out.push('\n');
        }
        crate::atomic::write(&self.log_path(set_id, branch), out.as_bytes())
            .map_err(|e| folder_err(&self.root, e))
    }

    fn list_branch_names(&self, set_id: &str) -> Result<Vec<String>, RemoteError> {
        let dir = self.ref_dir(set_id);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(folder_err(&dir, error)),
        };
        let mut branches = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| folder_err(&dir, e))?;
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with(".tmp-") || check_branch_name(&name).is_err() {
                continue;
            }
            branches.push(name);
        }
        branches.sort_by(|a, b| {
            let a_non_main = a != MAIN_BRANCH;
            let b_non_main = b != MAIN_BRANCH;
            (a_non_main, a).cmp(&(b_non_main, b))
        });
        Ok(branches)
    }

    fn resolve_commit_prefix(&self, raw: &str) -> Result<ObjectId, FetchError> {
        let prefix = raw.trim().to_ascii_lowercase();
        if prefix.len() < 4 || prefix.len() > 64 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FetchError::Remote(self.refused(
                400,
                Some("invalid_commit_prefix"),
                format!("`{raw}` is not a commit hash prefix (expected 4 to 64 hex characters)."),
            )));
        }
        if prefix.len() == 64 {
            let id: ObjectId = prefix
                .parse()
                .map_err(|_| FetchError::BadAnswer(format!("`{raw}` is not a commit hash")))?;
            match self.store.get(&id) {
                Ok((ObjectKind::Commit, _)) => return Ok(id),
                Ok(_) => {
                    return Err(FetchError::Remote(self.refused(
                        404,
                        Some("not_found"),
                        format!("Object `{raw}` is not a commit."),
                    )));
                }
                Err(_) => {
                    return Err(FetchError::Remote(self.refused(
                        404,
                        Some("not_found"),
                        format!("No commit `{raw}` found in remote."),
                    )));
                }
            }
        }
        let shard = self.root.join(OBJECTS_DIR).join(&prefix[..2]);
        let entries = match fs::read_dir(&shard) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(FetchError::Remote(self.refused(
                    404,
                    Some("not_found"),
                    format!("No commit matching `{raw}` found in remote."),
                )));
            }
            Err(error) => return Err(FetchError::Remote(folder_err(&shard, error))),
        };
        let mut matches = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| FetchError::Remote(folder_err(&shard, e)))?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with(&prefix) || name.len() != 64 {
                continue;
            }
            let Ok(id) = name.parse::<ObjectId>() else {
                continue;
            };
            if matches!(self.store.get(&id), Ok((ObjectKind::Commit, _))) {
                matches.push(id);
            }
        }
        match matches.as_slice() {
            [] => Err(FetchError::Remote(self.refused(
                404,
                Some("not_found"),
                format!("No commit matching `{raw}` found in remote."),
            ))),
            [only] => Ok(*only),
            many => Err(FetchError::Remote(self.refused(
                400,
                Some("ambiguous_prefix"),
                format!(
                    "Commit prefix `{raw}` matches {} commits; give more characters.",
                    many.len()
                ),
            ))),
        }
    }
}

impl RemoteBackend for FolderRemote {
    fn label(&self) -> &str {
        &self.label
    }

    fn binding_key(&self) -> RemoteBinding {
        RemoteTarget::Folder(self.root.clone()).binding_key()
    }

    fn machine_name(&self) -> &str {
        &self.machine_name
    }

    fn inspect(&self) -> Result<RemoteRepoInfo, RemoteError> {
        let manifest = read_manifest(&self.root)?;
        let sets_file = read_sets_file(&self.root)?;
        let mut sets = Vec::with_capacity(sets_file.sets.len());
        for (set_id, rel_path) in sets_file.sets {
            if check_set_id(&set_id).is_err() {
                continue;
            }
            let branch_names = self.list_branch_names(&set_id)?;
            let mut branches = Vec::with_capacity(branch_names.len());
            for name in branch_names {
                let head_commit = read_ref_unchecked(&self.root, &set_id, &name)?;
                let head_save = match head_commit {
                    Some(commit_id) => Some(self.read_commit(&commit_id)?.save),
                    None => None,
                };
                branches.push(RemoteBranchInfo {
                    name,
                    head_commit,
                    head_save,
                });
            }
            let set_name = Path::new(&rel_path)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| set_id.clone());
            sets.push(RemoteSetInfo {
                set_id,
                session_id: 0,
                name: set_name,
                relative_path: Some(rel_path),
                branches,
            });
        }
        Ok(RemoteRepoInfo {
            name: manifest.name.unwrap_or_else(|| self.default_name()),
            daw: Some(manifest.daw),
            repo_id: 0,
            push_samples: PushSamples {
                enabled: manifest.push_samples,
                forced: false,
            },
            sets,
        })
    }

    fn set_push_samples(&self, on: bool) -> Result<PushSamples, RemoteError> {
        let _lock = self.lock()?;
        let mut manifest = read_manifest(&self.root)?;
        manifest.push_samples = on;
        write_manifest(&self.root, &manifest)?;
        Ok(PushSamples {
            enabled: on,
            forced: false,
        })
    }

    fn adopt_set(
        &self,
        set_id: &str,
        _file_name: &str,
        relative_path: &str,
        _local_path: Option<&str>,
        _local_filepath: Option<&str>,
    ) -> Result<i64, RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        let normalized =
            validate_relative_path(relative_path).map_err(|msg| self.refused(400, None, msg))?;
        let _lock = self.lock()?;
        let mut sets = read_sets_file(&self.root)?;
        if !sets.sets.contains_key(set_id) {
            sets.sets.insert(set_id.to_string(), normalized);
            write_sets_file(&self.root, &sets)?;
        }
        Ok(0)
    }

    fn missing_objects(&self, ids: &[ObjectId]) -> Result<Held, RemoteError> {
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for &id in ids {
            if seen.insert(id) && !self.store.contains(&id) {
                missing.push(id);
            }
        }
        Ok(Held {
            missing,
            claimed: Vec::new(),
        })
    }

    fn upload_limit(&self) -> Result<Option<usize>, RemoteError> {
        Ok(None)
    }

    fn push_pack(&self, pack: &[u8]) -> Result<Stored, RemoteError> {
        if pack.is_empty() {
            return Ok(Stored::default());
        }
        let records = read_pack_any(pack).map_err(|e| self.refused(400, None, e.to_string()))?;
        let mut batch = self.store.batch();
        let mut stored = 0;
        let mut known = 0;
        let mut seen_new = HashSet::new();
        for (id, (kind, body)) in records {
            if self.store.contains(&id) || !seen_new.insert(id) {
                known += 1;
            } else {
                let wrote = batch
                    .put(kind, &body)
                    .map_err(|e| folder_err(&self.root, e))?;
                if wrote != id {
                    return Err(folder_err(&self.root, format!("hash mismatch for {id}")));
                }
                stored += 1;
            }
        }
        batch.finish().map_err(|e| folder_err(&self.root, e))?;
        Ok(Stored { stored, known })
    }

    fn push_objects_direct(
        &self,
        store: &Store,
        objects: &[(ObjectId, ObjectKind)],
    ) -> Result<Option<Stored>, RemoteError> {
        let mut batch = self.store.batch();
        let mut stored = 0;
        let mut known = 0;
        let mut seen_new = HashSet::new();
        for &(id, expected_kind) in objects {
            if self.store.contains(&id) || !seen_new.insert(id) {
                known += 1;
                continue;
            }
            let (kind, body) = store
                .get(&id)
                .map_err(|e| folder_err(&self.root, format!("reading local object {id}: {e}")))?;
            if kind != expected_kind {
                return Err(folder_err(
                    &self.root,
                    format!("object {id} has kind {kind:?}, expected {expected_kind:?}"),
                ));
            }
            let wrote = batch
                .put(kind, &body)
                .map_err(|e| folder_err(&self.root, e))?;
            if wrote != id {
                return Err(folder_err(&self.root, format!("hash mismatch for {id}")));
            }
            stored += 1;
        }
        batch.finish().map_err(|e| folder_err(&self.root, e))?;
        Ok(Some(Stored { stored, known }))
    }

    fn requires_lineage_before_commits(&self) -> bool {
        true
    }

    fn push_saves(
        &self,
        store: &Store,
        set_id: &str,
        branch: &str,
        saves: &[(ObjectId, Save)],
        _local_path: Option<&str>,
        _local_filepath: Option<&str>,
    ) -> Result<(), RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        if saves.is_empty() {
            return Ok(());
        }

        // Persist Save objects and their referenced document objects into `objects/` via one
        // durable batch BEFORE updating `logs/<set_id>/<branch>` (protocol.md §3.3 #2).
        let mut leaves = LeafObjects::default();
        let mut to_copy = Vec::new();
        for (id, save) in saves {
            if !self.store.contains(id) {
                to_copy.push((*id, ObjectKind::Save));
            }
            if let Ok(objs) = save_objects_cached(store, save, &mut leaves) {
                for (obj_id, obj_kind) in objs {
                    if !self.store.contains(&obj_id) && store.contains(&obj_id) {
                        to_copy.push((obj_id, obj_kind));
                    }
                }
            }
        }
        if !to_copy.is_empty() {
            self.push_objects_direct(store, &to_copy)?;
        }

        let _lock = self.lock()?;
        let ids: Vec<ObjectId> = saves.iter().map(|(id, _)| *id).collect();
        self.append_log_unlocked(set_id, branch, &ids)
    }

    fn push_commits(
        &self,
        set_id: &str,
        branch: &str,
        commits: &[CommitItem],
    ) -> Result<(), RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        if commits.is_empty() {
            return Ok(());
        }

        // Verify all required objects are durable in `<remote-root>/objects/` before moving refs.
        let mut missing = Vec::new();
        for item in commits {
            if !self.store.contains(&item.hash) {
                missing.push(item.hash);
            }
            if !self.store.contains(&item.save_hash) {
                missing.push(item.save_hash);
            }
            for save in &item.saves {
                for obj in &save.objects {
                    if !self.store.contains(obj) {
                        missing.push(*obj);
                    }
                }
            }
        }
        if !missing.is_empty() {
            return Err(self.refused(
                409,
                Some("objects_not_held"),
                format!("Objects not held by this repo: {} missing", missing.len()),
            ));
        }

        let new_head = commits.last().expect("non-empty commits").hash;
        let _lock = self.lock()?;

        // Verify fast-forward rule under `lock` (protocol.md §3.3 #3).
        let old_head = read_ref_unchecked(&self.root, set_id, branch)?;
        if let Some(old) = old_head
            && old != new_head
            && !self.is_ancestor(&old, &new_head)?
        {
            return Err(self.refused(409, Some("not_fast_forward"), "not a fast-forward"));
        }

        // Verify every referenced merge parent exists in the remote store.
        for item in commits {
            if let Some(mp) = item.merge_parent_hash
                && !self.store.contains(&mp)
            {
                return Err(self.refused(
                    409,
                    Some("missing_merge_parent"),
                    format!("merge parent {mp} is not held by this remote"),
                ));
            }
        }

        let mut covered_saves = Vec::new();
        for item in commits {
            for save in &item.saves {
                covered_saves.push(save.hash);
            }
            covered_saves.push(item.save_hash);
        }
        self.append_log_unlocked(set_id, branch, &covered_saves)?;

        let ref_content = format!("{new_head}\n");
        crate::atomic::write(&self.ref_path(set_id, branch), ref_content.as_bytes())
            .map_err(|e| folder_err(&self.root, e))
    }

    fn push_segments(
        &self,
        set_id: &str,
        branch: &str,
        _machine: &str,
        segments: &[Segment],
    ) -> Result<(), RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        if segments.is_empty() {
            return Ok(());
        }
        let path = self.time_path(set_id, &self.machine_id, branch);
        let mut by_start: BTreeMap<i64, Segment> = read_segments_file(&path)?
            .into_iter()
            .map(|seg| (seg.start, seg))
            .collect();
        for seg in segments {
            if seg.end < seg.start {
                return Err(self.refused(
                    400,
                    None,
                    format!("segment end {} before start {}", seg.end, seg.start),
                ));
            }
            by_start
                .entry(seg.start)
                .and_modify(|existing| {
                    if seg.end > existing.end {
                        existing.end = seg.end;
                    }
                    existing.source = seg.source;
                })
                .or_insert(*seg);
        }
        let mut out = String::new();
        for seg in by_start.values() {
            let line = serde_json::to_string(seg).map_err(|e| folder_err(&path, e))?;
            out.push_str(&line);
            out.push('\n');
        }
        crate::atomic::write(&path, out.as_bytes()).map_err(|e| folder_err(&path, e))
    }

    fn fetch_objects(&self, ids: &[ObjectId]) -> Result<HashMap<ObjectId, Object>, FetchError> {
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        let mut missing = Vec::new();
        for &id in ids {
            if seen.insert(id) {
                if self.store.contains(&id) {
                    unique.push(id);
                } else {
                    missing.push(id);
                }
            }
        }
        if !missing.is_empty() {
            return Err(FetchError::Incomplete(missing));
        }
        let mut objects = HashMap::with_capacity(unique.len());
        for id in unique {
            let obj = self.store.get(&id)?;
            objects.insert(id, obj);
        }
        Ok(objects)
    }

    fn lookup_commit(&self, selector: &CommitSelector) -> Result<RemoteCommitInfo, FetchError> {
        let prefix = match selector {
            CommitSelector::HashPrefix(prefix) => prefix,
            CommitSelector::HubId(id) => {
                return Err(FetchError::Remote(self.refused(
                    400,
                    Some("invalid_commit_selector"),
                    format!(
                        "Folder remotes identify commits by hash prefix, not numeric hub id `{id}`."
                    ),
                )));
            }
        };
        let hash = self.resolve_commit_prefix(prefix)?;
        let commit = self.read_commit(&hash)?;
        Ok(RemoteCommitInfo {
            hash,
            save_hash: Some(commit.save),
            branch: commit.branch,
            set_id: commit.set_id,
            repo_id: 0,
            session_id: 0,
        })
    }

    fn rename_set(
        &self,
        set_id: &str,
        _new_file_name: &str,
        new_relative_path: &str,
        _local_filepath: Option<&str>,
    ) -> Result<(), RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        let normalized = validate_relative_path(new_relative_path)
            .map_err(|msg| self.refused(400, None, msg))?;
        let _lock = self.lock()?;
        let mut sets = read_sets_file(&self.root)?;
        if !sets.sets.contains_key(set_id) {
            return Err(self.refused(404, Some("not_found"), format!("no set `{set_id}`")));
        }
        sets.sets.insert(set_id.to_string(), normalized);
        write_sets_file(&self.root, &sets)
    }

    fn rename_branch(
        &self,
        set_id: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(old_name).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(new_name).map_err(|e| self.refused(400, None, e.to_string()))?;
        if old_name.eq_ignore_ascii_case(MAIN_BRANCH) || new_name.eq_ignore_ascii_case(MAIN_BRANCH)
        {
            return Err(self.refused(400, None, "cannot rename the `main` branch"));
        }
        let _lock = self.lock()?;
        let existing = self.list_branch_names(set_id)?;
        if !existing.iter().any(|b| b == old_name) {
            return Err(self.refused(404, Some("not_found"), format!("no branch `{old_name}`")));
        }
        if old_name == new_name {
            return Ok(());
        }
        let new_folded = new_name.to_lowercase();
        let old_folded = old_name.to_lowercase();
        if existing
            .iter()
            .any(|b| b.to_lowercase() == new_folded && b != old_name)
        {
            return Err(self.refused(
                409,
                Some("branch_exists"),
                format!("a branch named `{new_name}` already exists"),
            ));
        }

        let old_ref = self.ref_path(set_id, old_name);
        let new_ref = self.ref_path(set_id, new_name);
        let ref_bytes = fs::read(&old_ref).map_err(|e| folder_err(&old_ref, e))?;
        if old_folded == new_folded {
            // Case-only rename on case-insensitive filesystems (macOS/Windows): remove old first
            // after reading its bytes, then atomically write the new name.
            fs::remove_file(&old_ref).map_err(|e| folder_err(&old_ref, e))?;
            crate::atomic::write(&new_ref, &ref_bytes).map_err(|e| folder_err(&new_ref, e))?;
        } else {
            crate::atomic::write(&new_ref, &ref_bytes).map_err(|e| folder_err(&new_ref, e))?;
            fs::remove_file(&old_ref).map_err(|e| folder_err(&old_ref, e))?;
        }

        let old_log = self.log_path(set_id, old_name);
        if old_log.exists() {
            let new_log = self.log_path(set_id, new_name);
            let log_bytes = fs::read(&old_log).map_err(|e| folder_err(&old_log, e))?;
            if old_folded == new_folded {
                fs::remove_file(&old_log).map_err(|e| folder_err(&old_log, e))?;
                crate::atomic::write(&new_log, &log_bytes).map_err(|e| folder_err(&new_log, e))?;
            } else {
                crate::atomic::write(&new_log, &log_bytes).map_err(|e| folder_err(&new_log, e))?;
                fs::remove_file(&old_log).map_err(|e| folder_err(&old_log, e))?;
            }
        }
        Ok(())
    }

    fn delete_branch(&self, set_id: &str, branch: &str) -> Result<(), RemoteError> {
        check_set_id(set_id).map_err(|e| self.refused(400, None, e.to_string()))?;
        check_branch_name(branch).map_err(|e| self.refused(400, None, e.to_string()))?;
        if branch.eq_ignore_ascii_case(MAIN_BRANCH) {
            return Err(self.refused(400, None, "cannot delete the `main` branch"));
        }
        let _lock = self.lock()?;
        let ref_path = self.ref_path(set_id, branch);
        match fs::remove_file(&ref_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(self.refused(404, Some("not_found"), format!("no branch `{branch}`")))
            }
            Err(error) => Err(folder_err(&ref_path, error)),
        }
    }

    fn bind_cloned_repo(&self, repo: &Repo) -> Result<(), RepoError> {
        repo.bind_folder_remote(&self.root)
    }

    fn matches_repo(&self, repo: &Repo) -> bool {
        let Ok(Some(bound)) = repo.folder_remote() else {
            return false;
        };
        let bound_canon = bound.canonicalize().unwrap_or(bound);
        bound_canon == self.root
    }
}

fn folder_err(path: &Path, reason: impl std::fmt::Display) -> RemoteError {
    RemoteError::Folder {
        path: path.display().to_string(),
        reason: reason.to_string(),
    }
}

fn read_manifest(root: &Path) -> Result<FolderManifest, RemoteError> {
    let path = root.join(MANIFEST_FILE);
    let text = fs::read_to_string(&path).map_err(|e| folder_err(&path, e))?;
    let manifest: FolderManifest = toml::from_str(&text).map_err(|e| folder_err(&path, e))?;
    if manifest.format != FOLDER_REMOTE_FORMAT {
        return Err(folder_err(
            &path,
            format!(
                "unsupported folder remote format {} (expected {FOLDER_REMOTE_FORMAT})",
                manifest.format
            ),
        ));
    }
    Ok(manifest)
}

fn write_manifest(root: &Path, manifest: &FolderManifest) -> Result<(), RemoteError> {
    let path = root.join(MANIFEST_FILE);
    let text = toml::to_string(manifest).map_err(|e| folder_err(&path, e))?;
    crate::atomic::write(&path, text.as_bytes()).map_err(|e| folder_err(&path, e))
}

fn read_sets_file(root: &Path) -> Result<RemoteSetsFile, RemoteError> {
    let path = root.join(SETS_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|e| folder_err(&path, e)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(RemoteSetsFile::default()),
        Err(error) => Err(folder_err(&path, error)),
    }
}

fn write_sets_file(root: &Path, file: &RemoteSetsFile) -> Result<(), RemoteError> {
    let path = root.join(SETS_FILE);
    let text = toml::to_string(file).map_err(|e| folder_err(&path, e))?;
    crate::atomic::write(&path, text.as_bytes()).map_err(|e| folder_err(&path, e))
}

fn read_ref_unchecked(
    root: &Path,
    set_id: &str,
    branch: &str,
) -> Result<Option<ObjectId>, RemoteError> {
    let path = root.join(REFS_SETS_DIR).join(set_id).join(branch);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(folder_err(&path, error)),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<ObjectId>()
        .map(Some)
        .map_err(|e| folder_err(&path, format!("invalid commit ref `{trimmed}`: {e}")))
}

fn read_log_unchecked(
    root: &Path,
    set_id: &str,
    branch: &str,
) -> Result<Vec<ObjectId>, RemoteError> {
    let path = root.join(LOGS_DIR).join(set_id).join(branch);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(folder_err(&path, error)),
    };
    let mut ids = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = trimmed
            .parse::<ObjectId>()
            .map_err(|e| folder_err(&path, format!("invalid save id `{trimmed}`: {e}")))?;
        ids.push(id);
    }
    Ok(ids)
}

fn read_segments_file(path: &Path) -> Result<Vec<Segment>, RemoteError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(folder_err(path, error)),
    };
    let mut segments = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Segment>(trimmed) {
            Ok(seg) => segments.push(seg),
            // Drop a truncated trailing line (same rule as local `.dit/time/`).
            Err(_) if idx + 1 == lines.len() => break,
            Err(error) => return Err(folder_err(path, format!("invalid segment line: {error}"))),
        }
    }
    Ok(segments)
}

fn validate_relative_path(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().replace('\\', "/");
    let path = Path::new(&normalized);
    if normalized.is_empty() || path.is_absolute() || normalized.starts_with('/') {
        return Err(format!("invalid relative set path `{raw}`"));
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let Some(s) = part.to_str() else {
                    return Err(format!("invalid UTF-8 in set path `{raw}`"));
                };
                let lower = s.to_lowercase();
                if lower == ".dit" || lower == "samples" {
                    return Err(format!("set path `{raw}` cannot sit inside `{s}`"));
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("set path `{raw}` escapes the repository root"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("invalid relative set path `{raw}`"));
    }
    Ok(parts.join("/"))
}

fn default_machine_id(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    hex::encode(&digest[..16])
}
