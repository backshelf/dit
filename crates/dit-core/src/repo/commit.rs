//! Commits: a save the producer named, forming a DAG per set.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::save::{epoch_millis, json_error};
use super::{Repo, RepoError, Save};
use crate::store::{ObjectId, ObjectKind, ObjectRead, StoreError};

#[cfg(test)]
thread_local! {
    static COMMIT_READ_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_commit_read_count() {
    COMMIT_READ_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn commit_read_count() -> usize {
    COMMIT_READ_COUNT.with(std::cell::Cell::get)
}

/// A parsed branch save log together with a first-occurrence index for `O(1)`
/// position lookups matching `Iterator::position`.
struct IndexedLog {
    saves: Vec<ObjectId>,
    first_index: HashMap<ObjectId, usize>,
}

impl IndexedLog {
    fn from_saves(saves: Vec<ObjectId>) -> Self {
        let mut first_index = HashMap::with_capacity(saves.len());
        for (idx, &save_id) in saves.iter().enumerate() {
            first_index.entry(save_id).or_insert(idx);
        }
        Self { saves, first_index }
    }

    fn position(&self, save_id: &ObjectId) -> Option<usize> {
        self.first_index.get(save_id).copied()
    }
}

/// Walk-scoped cache of parsed branch save logs and already-read `Commit`
/// objects. Dropped when the walk finishes so concurrent writers cannot leave
/// stale state across calls.
#[derive(Default)]
pub(crate) struct HistoryWalk {
    logs: HashMap<String, HashMap<String, IndexedLog>>,
    commits: HashMap<ObjectId, Commit>,
}

impl HistoryWalk {
    pub(crate) fn read_commit(&mut self, repo: &Repo, id: &ObjectId) -> Result<&Commit, RepoError> {
        if !self.commits.contains_key(id) {
            let commit = repo.read_commit(id)?;
            self.commits.insert(*id, commit);
        }
        Ok(&self.commits[id])
    }

    fn indexed_log(
        &mut self,
        repo: &Repo,
        set_id: &str,
        branch: &str,
    ) -> Result<&IndexedLog, RepoError> {
        let missing = !self
            .logs
            .get(set_id)
            .is_some_and(|branches| branches.contains_key(branch));
        if missing {
            let log = repo.log(set_id, branch)?;
            self.logs
                .entry(set_id.to_string())
                .or_default()
                .insert(branch.to_string(), IndexedLog::from_saves(log));
        }
        Ok(&self.logs[set_id][branch])
    }
}

/// Who made a commit: the producer, or dit on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitKind {
    User,
    Checkpoint,
}

/// A save with a message and an author, on one branch of a set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub set_id: String,
    pub branch: String,
    pub save: ObjectId,
    /// The branch head this commit was made on top of; `None` for the first
    /// commit of a lineage.
    pub parent: Option<ObjectId>,
    /// The second parent of a merge commit; omitted from JSON when `None` so
    /// existing non-merge commit hashes never change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_parent: Option<ObjectId>,
    pub message: String,
    pub author: String,
    pub kind: CommitKind,
    /// Milliseconds since the Unix epoch.
    pub at: i64,
}

/// A commit with the saves it gathers, as `history` lists them.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub id: ObjectId,
    pub commit: Commit,
    /// The saves recorded since the parent commit's save, up to the commit's
    /// own, in log order, each with its id.
    pub saves: Vec<(ObjectId, Save)>,
}

impl Repo {
    /// Names the latest save of a branch, moves the branch to the new commit
    /// and returns its id. Refused with `NothingToCommit` when the branch head
    /// already names a save in the same state (the same tree and the same
    /// sample bytes); a branch without a head takes its first commit whatever
    /// the save is.
    pub fn commit(
        &self,
        set_id: &str,
        branch: &str,
        message: &str,
        author: &str,
        kind: CommitKind,
    ) -> Result<ObjectId, RepoError> {
        let _lock = self.lock()?;
        self.check_no_operation_in_progress()?;
        let latest_id = self
            .log(set_id, branch)?
            .pop()
            .ok_or_else(|| RepoError::NoSaves(format!("{set_id} on {branch}")))?;
        let latest = self.read_save(&latest_id)?;

        let head = self.read_ref(set_id, branch)?;
        if let Some(head_id) = &head {
            let head_commit = self.read_commit(head_id)?;
            if self.same_effective_state(&self.read_save(&head_commit.save)?, &latest)? {
                return Err(RepoError::NothingToCommit {
                    since: head_commit.message,
                });
            }
        }

        let commit = Commit {
            set_id: set_id.to_string(),
            branch: branch.to_string(),
            save: latest_id,
            parent: head,
            merge_parent: None,
            message: message.to_string(),
            author: author.to_string(),
            kind,
            at: epoch_millis(SystemTime::now()),
        };
        let id = self.store_commit_unlocked(&commit)?;
        self.write_ref_unlocked(set_id, branch, &id)?;
        Ok(id)
    }

    /// Stores a `Commit` object in the object store. Caller holds the repo lock.
    pub(super) fn store_commit_unlocked(&self, commit: &Commit) -> Result<ObjectId, RepoError> {
        Ok(self.store.put(
            ObjectKind::Commit,
            &serde_json::to_vec(commit).map_err(json_error)?,
        )?)
    }

    /// Builds a [`HistoryEntry`] for a single commit using a walk-scoped cache,
    /// gathering the saves of its own branch's log after its first parent's save
    /// up to its own inclusive. Falls back to the commit's own save when its
    /// save is absent from local logs.
    pub(crate) fn history_entry_with_walk(
        &self,
        id: ObjectId,
        commit: Commit,
        walk: &mut HistoryWalk,
    ) -> Result<HistoryEntry, RepoError> {
        let parent_save = commit
            .parent
            .map(|parent_id| walk.read_commit(self, &parent_id).map(|parent| parent.save))
            .transpose()?;
        let log = walk.indexed_log(self, &commit.set_id, &commit.branch)?;
        let saves = match log.position(&commit.save) {
            Some(end) => {
                let start = parent_save
                    .and_then(|save| log.position(&save))
                    .map_or(0, |at| (at + 1).min(end + 1));
                log.saves[start..=end]
                    .iter()
                    .map(|save| self.read_save(save).map(|read| (*save, read)))
                    .collect::<Result<Vec<_>, _>>()?
            }
            // A commit that came from the hub (`restore`) or a deleted branch whose
            // log is gone: its save stands on its own.
            None => vec![(commit.save, self.read_save(&commit.save)?)],
        };
        Ok(HistoryEntry { id, commit, saves })
    }

    /// How many saves of a branch were recorded after the one its head commit names: all of them with no head, or
    /// when the head's save is in another branch's log.
    pub fn saves_since_commit(&self, set_id: &str, branch: &str) -> Result<usize, RepoError> {
        let log = self.log(set_id, branch)?;
        let Some(head) = self.read_ref(set_id, branch)? else {
            return Ok(log.len());
        };
        let head_save = self.read_commit(&head)?.save;
        Ok(log
            .iter()
            .rposition(|id| *id == head_save)
            .map_or(log.len(), |at| log.len() - at - 1))
    }

    /// Whether a commit would be accepted now: the branch's latest save is in a different state from the head
    /// commit's save, or there is a save and no head. `false` with no save.
    pub fn working_changed(&self, set_id: &str, branch: &str) -> Result<bool, RepoError> {
        let Some(latest) = self.log(set_id, branch)?.pop() else {
            return Ok(false);
        };
        let Some(head) = self.read_ref(set_id, branch)? else {
            return Ok(true);
        };
        let head_save = self.read_commit(&head)?.save;
        Ok(!self.same_effective_state(&self.read_save(&latest)?, &self.read_save(&head_save)?)?)
    }

    /// Reads a stored Commit object.
    pub fn read_commit(&self, id: &ObjectId) -> Result<Commit, RepoError> {
        #[cfg(test)]
        COMMIT_READ_COUNT.with(|count| count.set(count.get() + 1));
        match self.store.get(id)? {
            (ObjectKind::Commit, body) => Ok(serde_json::from_slice(&body).map_err(json_error)?),
            (other, _) => Err(StoreError::Malformed(format!(
                "object {id} is a {other:?}, not a Commit"
            ))
            .into()),
        }
    }

    /// The commits reachable from a branch head along first-parent links, newest
    /// first, each with the saves of its own branch's log after its parent's save
    /// up to its own. A walk from a branch crosses into the commits it was
    /// checked out from. Cycle-safe.
    /// A commit whose save is in no log here (one restored from the hub) has that save alone.
    pub fn history(&self, set_id: &str, branch: &str) -> Result<Vec<HistoryEntry>, RepoError> {
        let mut walk = HistoryWalk::default();
        let mut entries = Vec::new();
        let mut visited = HashSet::new();
        let mut current = self.read_ref(set_id, branch)?;
        while let Some(id) = current {
            if !visited.insert(id) {
                break;
            }
            let commit = walk.read_commit(self, &id)?.clone();
            current = commit.parent;
            entries.push(self.history_entry_with_walk(id, commit, &mut walk)?);
        }
        Ok(entries)
    }

    /// Every commit reachable from a branch head across both `parent` and
    /// `merge_parent` links, cycle-safe, ordered newest-first (breadth-first from
    /// head, visiting `parent` before `merge_parent`).
    pub fn history_dag(&self, set_id: &str, branch: &str) -> Result<Vec<HistoryEntry>, RepoError> {
        let Some(head) = self.read_ref(set_id, branch)? else {
            return Ok(Vec::new());
        };
        let mut walk = HistoryWalk::default();
        let mut entries = Vec::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(head);
        queue.push_back(head);
        while let Some(id) = queue.pop_front() {
            let commit = walk.read_commit(self, &id)?.clone();
            for parent_id in commit.parent.into_iter().chain(commit.merge_parent) {
                if visited.insert(parent_id) {
                    queue.push_back(parent_id);
                }
            }
            entries.push(self.history_entry_with_walk(id, commit, &mut walk)?);
        }
        Ok(entries)
    }

    /// Returns `true` when `ancestor` is reachable from `descendant` along
    /// `parent` and `merge_parent` links (including when `ancestor == descendant`).
    #[cfg(feature = "remote")]
    pub(crate) fn is_ancestor(&self, ancestor: &ObjectId, descendant: &ObjectId) -> bool {
        let mut queue = VecDeque::from([*descendant]);
        let mut seen = HashSet::from([*descendant]);
        while let Some(id) = queue.pop_front() {
            if id == *ancestor {
                return true;
            }
            if let Ok(commit) = self.read_commit(&id) {
                for parent in commit.parent.into_iter().chain(commit.merge_parent) {
                    if seen.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        false
    }
}
