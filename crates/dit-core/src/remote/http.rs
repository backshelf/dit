//! [`HttpRemote`]: [`super::backend::Remote`] implementation backed by an HTTP dit hub
//! (`hub.rs` / `client.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};

use serde::Serialize;

use super::backend::{
    CommitAncestryEntry, CommitSelector, Remote as RemoteBackend, RemoteBranchInfo,
    RemoteCommitInfo, RemoteRepoInfo, RemoteSetInfo,
};
use super::fetch_objects::{
    FetchError, MAX_FETCH_BYTES, OBJECTS_MISSING_CODE, Object, missing_hashes, read_records,
};
use super::hub::{self, CommitItem, Held, HubRepo, Stored};
use super::{HUB_PREFIX, Instance, Remote as HttpSession, RemoteError, hub_name};
use crate::repo::{PushSamples, RemoteBinding, Repo, RepoError, Save, Segment};
use crate::store::{ObjectId, Store};

/// Generic HTTP hub backend implementing [`RemoteBackend`].
///
/// Wraps a signed-in [`HttpSession`] (`dit_core::remote::Remote`) and targets a specific
/// remote repository id (`repo_id`). When constructed via [`HttpRemote::for_commit_lookup`],
/// `repo_id` starts at `0` and is populated by [`RemoteBackend::lookup_commit`].
pub struct HttpRemote<'a> {
    session: &'a HttpSession,
    repo_id: AtomicI64,
}

impl<'a> HttpRemote<'a> {
    /// Creates an HTTP hub remote bound to `repo_id`.
    pub fn new(session: &'a HttpSession, repo_id: i64) -> Self {
        Self {
            session,
            repo_id: AtomicI64::new(repo_id),
        }
    }

    /// Creates an HTTP hub remote for commit lookup (`restore`) before the target repo id is known.
    pub fn for_commit_lookup(session: &'a HttpSession) -> Self {
        Self::new(session, 0)
    }

    pub fn session(&self) -> &'a HttpSession {
        self.session
    }

    pub fn repo_id(&self) -> i64 {
        self.repo_id.load(Ordering::Relaxed)
    }

    fn hub_repo(&self) -> HubRepo<'a> {
        HubRepo {
            remote: self.session,
            id: self.repo_id(),
        }
    }

    fn parse_optional_hash(&self, raw: Option<&str>) -> Result<Option<ObjectId>, RemoteError> {
        match raw {
            Some(text) if !text.is_empty() => {
                text.parse::<ObjectId>()
                    .map(Some)
                    .map_err(|_| RemoteError::Unexpected {
                        host: self.label().to_string(),
                        detail: format!("`{text}` is not an object hash"),
                    })
            }
            _ => Ok(None),
        }
    }
}

#[derive(Serialize)]
struct FetchBody<'a> {
    hashes: &'a [ObjectId],
}

impl RemoteBackend for HttpRemote<'_> {
    fn label(&self) -> &str {
        self.session.client().instance().host()
    }

    fn binding_key(&self) -> RemoteBinding {
        RemoteBinding {
            instance: self.session.client().instance().url().to_string(),
            repo: self.repo_id(),
        }
    }

    fn machine_name(&self) -> &str {
        hub_name(self.session.client().machine())
    }

    fn inspect(&self) -> Result<RemoteRepoInfo, RemoteError> {
        let hub_repo = hub::repo(self.session, self.repo_id())?;
        let push_samples = hub_repo.push_samples();
        let mut sets = Vec::with_capacity(hub_repo.sets.len());
        for set in hub_repo.sets {
            let mut branches = Vec::with_capacity(set.branches.len());
            for branch in set.branches {
                branches.push(RemoteBranchInfo {
                    name: branch.name,
                    head_commit: self.parse_optional_hash(branch.head_commit_hash.as_deref())?,
                    head_save: self.parse_optional_hash(branch.save_hash.as_deref())?,
                });
            }
            sets.push(RemoteSetInfo {
                set_id: set.dit_set_id,
                session_id: set.session_id,
                name: set.session_name,
                relative_path: set.relative_path,
                branches,
            });
        }
        Ok(RemoteRepoInfo {
            name: hub_repo.name,
            daw: hub_repo.daw,
            repo_id: if hub_repo.id != 0 {
                hub_repo.id
            } else {
                self.repo_id()
            },
            push_samples,
            sets,
        })
    }

    fn set_push_samples(&self, on: bool) -> Result<PushSamples, RemoteError> {
        Ok(hub::set_push_samples(self.session, self.repo_id(), on)?.push_samples())
    }

    fn adopt_set(
        &self,
        set_id: &str,
        file_name: &str,
        _relative_path: &str,
        local_path: Option<&str>,
        local_filepath: Option<&str>,
    ) -> Result<i64, RemoteError> {
        self.hub_repo()
            .adopt_set(set_id, file_name, local_path, local_filepath)
    }

    fn missing_objects(&self, ids: &[ObjectId]) -> Result<Held, RemoteError> {
        self.hub_repo().missing(ids)
    }

    fn upload_limit(&self) -> Result<Option<usize>, RemoteError> {
        hub::upload_limit(self.session).map(Some)
    }

    fn push_pack(&self, pack: &[u8]) -> Result<Stored, RemoteError> {
        self.hub_repo().push_pack(pack)
    }

    fn push_saves(
        &self,
        _store: &Store,
        set_id: &str,
        branch: &str,
        saves: &[(ObjectId, Save)],
        local_path: Option<&str>,
        local_filepath: Option<&str>,
    ) -> Result<(), RemoteError> {
        self.hub_repo()
            .push_saves(set_id, branch, saves, local_path, local_filepath)
    }

    fn push_commits(
        &self,
        set_id: &str,
        branch: &str,
        commits: &[CommitItem],
    ) -> Result<(), RemoteError> {
        self.hub_repo().push_commits(set_id, branch, commits)
    }

    fn push_segments(
        &self,
        set_id: &str,
        branch: &str,
        machine: &str,
        segments: &[Segment],
    ) -> Result<(), RemoteError> {
        self.hub_repo()
            .push_segments(set_id, branch, machine, segments)
    }

    fn fetch_objects(&self, ids: &[ObjectId]) -> Result<HashMap<ObjectId, Object>, FetchError> {
        let bytes = match self.session.post_for_bytes(
            &format!("{HUB_PREFIX}/repos/{}/objects/fetch", self.repo_id()),
            &FetchBody { hashes: ids },
            MAX_FETCH_BYTES,
        ) {
            Ok(bytes) => bytes,
            Err(RemoteError::Refused {
                status: 409,
                code: Some(code),
                details,
                ..
            }) if code == OBJECTS_MISSING_CODE => {
                return Err(FetchError::Incomplete(missing_hashes(details.as_ref())?));
            }
            Err(error) => return Err(error.into()),
        };
        let mut objects = HashMap::with_capacity(ids.len());
        read_records(&bytes, ids, &mut objects)?;
        Ok(objects)
    }

    fn commit_ancestry(
        &self,
        set_id: &str,
        _session_id: i64,
        tips: &[ObjectId],
        local_store: Option<&Store>,
    ) -> Result<Option<Vec<CommitAncestryEntry>>, FetchError> {
        const PAGE_LIMIT: usize = 500;
        let repo_id = self.repo_id();
        if repo_id <= 0 || set_id.is_empty() || tips.is_empty() {
            return Ok(None);
        }

        let mut by_hash: HashMap<ObjectId, AncestryLink> = HashMap::new();
        let mut before: Option<i64> = None;
        let mut seen_cursors: HashSet<i64> = HashSet::new();

        loop {
            let page = match hub::list_set_commits(
                self.session,
                repo_id,
                set_id,
                None,
                before,
                Some(PAGE_LIMIT),
            ) {
                Ok(rows) => rows,
                Err(RemoteError::Refused { status: 404, .. }) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let count = page.len();
            let tail_id = page.last().map(|row| row.id);
            for row in page {
                let Ok(hash) = row.hash.parse::<ObjectId>() else {
                    continue;
                };
                let parent = row
                    .parent_hash
                    .as_deref()
                    .and_then(|raw| raw.parse::<ObjectId>().ok());
                let merge_parent = row
                    .merge_parent_hash
                    .as_deref()
                    .and_then(|raw| raw.parse::<ObjectId>().ok());
                let save = row
                    .save_hash
                    .as_deref()
                    .and_then(|raw| raw.parse::<ObjectId>().ok());
                by_hash.entry(hash).or_insert((parent, merge_parent, save));
            }

            if ancestry_complete(&by_hash, tips, local_store) || count < PAGE_LIMIT {
                break;
            }
            let Some(cursor) = tail_id else {
                break;
            };
            if !seen_cursors.insert(cursor) {
                break;
            }
            before = Some(cursor);
        }

        let mut out = Vec::new();
        let mut visited: HashSet<ObjectId> = HashSet::new();
        let mut stack: Vec<ObjectId> = tips.to_vec();
        while let Some(id) = stack.pop() {
            if !visited.insert(id) || local_store.is_some_and(|s| s.contains(&id)) {
                continue;
            }
            if let Some(&(parent, merge_parent, save)) = by_hash.get(&id) {
                out.push((id, save));
                if let Some(p) = parent {
                    stack.push(p);
                }
                if let Some(mp) = merge_parent {
                    stack.push(mp);
                }
            }
        }
        Ok(Some(out))
    }

    fn lookup_commit(&self, selector: &CommitSelector) -> Result<RemoteCommitInfo, FetchError> {
        let commit_id = match selector {
            CommitSelector::HubId(id) => *id,
            CommitSelector::HashPrefix(prefix) => {
                return Err(FetchError::Remote(RemoteError::Refused {
                    host: self.label().to_string(),
                    status: 400,
                    code: Some("invalid_commit_selector".to_string()),
                    details: None,
                    message: format!(
                        "HTTP remotes restore by numeric commit id, not hash prefix `{prefix}`."
                    ),
                }));
            }
        };
        let view = hub::get_commit(self.session, commit_id)?;
        let hash = view
            .hash
            .parse::<ObjectId>()
            .map_err(|_| FetchError::BadAnswer(format!("`{}` is not a commit hash", view.hash)))?;
        let save_hash = match view.save_hash.as_deref() {
            Some(raw) => Some(raw.parse::<ObjectId>().map_err(|_| {
                FetchError::BadAnswer("a save hash that is not a hash".to_string())
            })?),
            None => None,
        };
        let set_id = view
            .dit_set_id
            .ok_or_else(|| FetchError::BadAnswer("commit has no ditSetId".to_string()))?;
        if self.repo_id() == 0 {
            self.repo_id.store(view.repo_id, Ordering::Relaxed);
        }
        Ok(RemoteCommitInfo {
            hash,
            save_hash,
            branch: view.branch,
            set_id,
            repo_id: view.repo_id,
            session_id: view.session_id,
        })
    }

    fn rename_set(
        &self,
        set_id: &str,
        new_file_name: &str,
        _new_relative_path: &str,
        local_filepath: Option<&str>,
    ) -> Result<(), RemoteError> {
        hub::rename_set(
            self.session,
            self.repo_id(),
            set_id,
            new_file_name,
            local_filepath,
        )?;
        Ok(())
    }

    fn rename_branch(
        &self,
        set_id: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), RemoteError> {
        hub::rename_branch(self.session, self.repo_id(), set_id, old_name, new_name)?;
        Ok(())
    }

    fn delete_branch(&self, set_id: &str, branch: &str) -> Result<(), RemoteError> {
        hub::delete_branch(self.session, self.repo_id(), set_id, branch)
    }

    fn bind_cloned_repo(&self, repo: &Repo) -> Result<(), RepoError> {
        repo.bind_remote(&self.binding_key())
    }

    fn matches_repo(&self, repo: &Repo) -> bool {
        let Ok(Some(binding)) = repo.remote_binding() else {
            return false;
        };
        let bound = Instance::parse(&binding.instance).ok();
        binding.repo == self.repo_id() && bound.as_ref() == Some(self.session.client().instance())
    }
}

/// `(parent, merge_parent, save)` pointers indexed by commit `ObjectId`.
type AncestryLink = (Option<ObjectId>, Option<ObjectId>, Option<ObjectId>);

/// Returns `true` when every ancestor reachable from `tips` (stopping at commits
/// already held in `local_store`) is present in `by_hash`.
fn ancestry_complete(
    by_hash: &HashMap<ObjectId, AncestryLink>,
    tips: &[ObjectId],
    local_store: Option<&Store>,
) -> bool {
    let mut visited: HashSet<ObjectId> = HashSet::new();
    let mut stack: Vec<ObjectId> = tips.to_vec();
    while let Some(id) = stack.pop() {
        if !visited.insert(id) || local_store.is_some_and(|s| s.contains(&id)) {
            continue;
        }
        let Some(&(parent, merge_parent, _)) = by_hash.get(&id) else {
            return false;
        };
        if let Some(p) = parent {
            stack.push(p);
        }
        if let Some(mp) = merge_parent {
            stack.push(mp);
        }
    }
    true
}
