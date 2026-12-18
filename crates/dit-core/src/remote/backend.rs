//! Generic remote backend trait for `clone`, `fetch`, `pull`, `push`, `restore`,
//! and branch/set metadata sync.
//!
//! Implementations include [`super::HttpRemote`] (generic HTTP hub protocol) and
//! [`super::FolderRemote`] (bare filesystem/NAS/synced folder layout per
//! `docs/protocol.md` Section 3).

use std::collections::HashMap;

use super::RemoteError;
use super::fetch_objects::{FetchError, Object};
use super::hub::{CommitItem, Held, Stored};
use crate::repo::{PushSamples, RemoteBinding, Repo, RepoError, Save, Segment};
use crate::store::{ObjectId, ObjectKind, Store};

/// Descriptor of a remote repository returned by [`Remote::inspect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRepoInfo {
    /// Human-readable repository name (used by `clone` for the default folder name).
    pub name: String,
    /// Optional DAW registry id (e.g. `"ableton"`).
    pub daw: Option<String>,
    /// Numeric hub repo id (`0` for non-hub backends such as [`super::FolderRemote`]).
    pub repo_id: i64,
    /// Whether this remote accepts sample objects.
    pub push_samples: PushSamples,
    /// Sets tracked on the remote, with their active branches.
    pub sets: Vec<RemoteSetInfo>,
}

/// One set held by a remote repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSetInfo {
    pub set_id: String,
    /// Hub session id (`0` for non-hub backends).
    pub session_id: i64,
    pub name: String,
    pub relative_path: Option<String>,
    pub branches: Vec<RemoteBranchInfo>,
}

impl RemoteSetInfo {
    /// Repo-relative main set path, falling back to `<name>.<default_ext>`
    /// when `relative_path` is absent or empty.
    pub fn effective_relative_path(&self, default_ext: &str) -> String {
        match self.relative_path.as_deref().map(str::trim) {
            Some(path) if !path.is_empty() => path.replace('\\', "/"),
            _ => format!("{}.{default_ext}", self.name),
        }
    }
}

/// One active branch of a set on a remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBranchInfo {
    pub name: String,
    pub head_commit: Option<ObjectId>,
    pub head_save: Option<ObjectId>,
}

/// Commit metadata resolved by [`Remote::lookup_commit`] for `restore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommitInfo {
    pub hash: ObjectId,
    pub save_hash: Option<ObjectId>,
    pub branch: String,
    pub set_id: String,
    pub repo_id: i64,
    pub session_id: i64,
}

/// `(commit_id, optional_save_id)` pair returned by [`Remote::commit_ancestry`].
pub type CommitAncestryEntry = (ObjectId, Option<ObjectId>);

/// Identifies a commit on a remote for [`Remote::lookup_commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitSelector {
    /// Numeric hub commit id (e.g. `GET /commits/:id`).
    HubId(i64),
    /// Full or abbreviated hex commit object hash (4 to 64 lowercase hex chars).
    HashPrefix(String),
}

/// Generic remote transport for `clone`, `fetch`, `pull`, `push`, and `restore`.
///
/// Re-exported at `dit_core::remote::RemoteBackend` while `dit_core::remote::Remote`
/// remains the HTTP session client struct.
pub trait Remote {
    /// Human-readable label for user-facing messages (e.g. host name or folder path).
    fn label(&self) -> &str;

    /// Stable key scoping local push watermarks (`.dit/refs/remote/<set>.json`)
    /// and offline pending mutations (`pending-hub.json`).
    fn binding_key(&self) -> RemoteBinding;

    /// Machine name stamped onto pushed time segments.
    fn machine_name(&self) -> &str;

    /// Inspects the remote repository: name, DAW id, push-samples setting, sets, and branch tips.
    fn inspect(&self) -> Result<RemoteRepoInfo, RemoteError>;

    /// Updates whether this remote accepts sample objects.
    fn set_push_samples(&self, on: bool) -> Result<PushSamples, RemoteError>;

    /// Registers or adopts a set on the remote and returns its remote session id (`0` for folder remotes).
    fn adopt_set(
        &self,
        set_id: &str,
        file_name: &str,
        relative_path: &str,
        local_path: Option<&str>,
        local_filepath: Option<&str>,
    ) -> Result<i64, RemoteError>;

    /// Negotiates which of `ids` the remote lacks and which were claimed without upload.
    fn missing_objects(&self, ids: &[ObjectId]) -> Result<Held, RemoteError>;

    /// Maximum pack size in bytes, or `None` when the backend transfers objects directly without
    /// pack size limits.
    fn upload_limit(&self) -> Result<Option<usize>, RemoteError>;

    /// Uploads a binary pack of content-addressed objects (Section 2 of `protocol.md`).
    fn push_pack(&self, pack: &[u8]) -> Result<Stored, RemoteError>;

    /// Optional direct object transfer from a local [`Store`] without pack buffering.
    /// Returns `Ok(None)` when callers should pack and invoke [`Remote::push_pack`].
    fn push_objects_direct(
        &self,
        _store: &Store,
        _objects: &[(ObjectId, ObjectKind)],
    ) -> Result<Option<Stored>, RemoteError> {
        Ok(None)
    }

    /// Whether [`Remote::push_commits`] requires each commit's `Commit` and `Save` objects to be
    /// persisted in the remote object store before advancing refs (true for [`super::FolderRemote`]).
    fn requires_lineage_before_commits(&self) -> bool {
        false
    }

    /// Records save metadata / log entries for `(set_id, branch)`.
    fn push_saves(
        &self,
        store: &Store,
        set_id: &str,
        branch: &str,
        saves: &[(ObjectId, Save)],
        local_path: Option<&str>,
        local_filepath: Option<&str>,
    ) -> Result<(), RemoteError>;

    /// Records commits for `(set_id, branch)` oldest first, advancing the remote branch ref.
    fn push_commits(
        &self,
        set_id: &str,
        branch: &str,
        commits: &[CommitItem],
    ) -> Result<(), RemoteError>;

    /// Records open-time segments for `(set_id, branch)`.
    fn push_segments(
        &self,
        set_id: &str,
        branch: &str,
        machine: &str,
        segments: &[Segment],
    ) -> Result<(), RemoteError>;

    /// Fetches and verifies the requested object ids from the remote.
    /// Returns [`FetchError::Incomplete`] listing every missing id when the remote lacks any of them.
    fn fetch_objects(&self, ids: &[ObjectId]) -> Result<HashMap<ObjectId, Object>, FetchError>;

    /// Optional bulk commit ancestry hint so HTTP hubs can learn a set's ancestor chain in one
    /// round-trip. Backends returning `Ok(None)` walk ancestors through `fetch_objects`.
    fn commit_ancestry(
        &self,
        _set_id: &str,
        _session_id: i64,
        _tips: &[ObjectId],
        _local_store: Option<&Store>,
    ) -> Result<Option<Vec<CommitAncestryEntry>>, FetchError> {
        Ok(None)
    }

    /// Resolves a commit selector (`HubId` or `HashPrefix`) for `restore`.
    fn lookup_commit(&self, selector: &CommitSelector) -> Result<RemoteCommitInfo, FetchError>;

    /// Renames a set's path on the remote without changing its `set_id` or history.
    fn rename_set(
        &self,
        set_id: &str,
        new_file_name: &str,
        new_relative_path: &str,
        local_filepath: Option<&str>,
    ) -> Result<(), RemoteError>;

    /// Renames an active branch on the remote.
    fn rename_branch(
        &self,
        set_id: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), RemoteError>;

    /// Deletes an active branch ref on the remote while keeping objects intact.
    fn delete_branch(&self, set_id: &str, branch: &str) -> Result<(), RemoteError>;

    /// Writes this remote's binding into `repo`'s `.dit/config.toml` (used by `clone`).
    fn bind_cloned_repo(&self, repo: &Repo) -> Result<(), RepoError>;

    /// Returns `true` when `repo` is bound to this remote (used by `restore` candidate search).
    fn matches_repo(&self, repo: &Repo) -> bool;
}
