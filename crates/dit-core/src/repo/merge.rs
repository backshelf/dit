//! Branch merging: DAG lowest-common-ancestor lookup, 3-way DAW document merge,
//! fast-forward handling, conflict state persistence (`.dit/MERGE_STATE`), and
//! Live-open guards.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::commit::{Commit, CommitKind};
use super::rebase::REBASE_STATE_FILE;
use super::refs::{
    MAIN_BRANCH, atomic_write, check_branch_name, check_set_id, read_optional, remove_if_exists,
};
use super::save::{FileState, epoch_millis, json_error};
use super::{Repo, RepoError, io_error};
use crate::merge::{MergeOutcome, MergeReport, TrackConflict, TrackPick};
use crate::store::ObjectId;

/// File name inside `.dit/` holding an in-progress merge's conflict state.
pub(super) const MERGE_STATE_FILE: &str = "MERGE_STATE";

/// Resolved state of two diverged branches from [`Repo::prepare_branch_op_unlocked`].
pub(super) struct BranchOpDiverged {
    pub target_branch: String,
    pub other_branch: String,
    pub target_file: PathBuf,
    pub target_head: ObjectId,
    pub other_head: ObjectId,
    pub target_commit: Commit,
    pub lca: ObjectId,
}

/// Outcome of the shared merge/rebase entry preamble [`Repo::prepare_branch_op_unlocked`].
pub(super) enum BranchOpPrep {
    UpToDate { head: ObjectId },
    FastForward { head: ObjectId },
    Diverged(Box<BranchOpDiverged>),
}

/// Persisted state of an in-progress 3-way merge that stopped on conflicts
/// (`.dit/MERGE_STATE`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeState {
    pub set_id: String,
    pub target_branch: String,
    pub source_branch: String,
    pub base_commit: ObjectId,
    pub ours_commit: ObjectId,
    pub theirs_commit: ObjectId,
    /// Save log length of `target_branch` when the merge paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_log_len: Option<usize>,
    /// SHA-256 hex digest of the target working file when the merge paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_file_fingerprint: Option<String>,
    pub conflicts: Vec<TrackConflict>,
    pub picks: BTreeMap<String, TrackPick>,
    pub author: String,
}

/// Outcome of [`Repo::merge`] or [`Repo::merge_continue`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum MergeResult {
    /// `source_branch` is already an ancestor of `target_branch`.
    UpToDate { head: ObjectId },
    /// `target_branch` was an ancestor of `source_branch` and fast-forwarded cleanly.
    FastForward { head: ObjectId },
    /// A 3-way merge succeeded and created a two-parent merge commit.
    Merged {
        commit: ObjectId,
        report: MergeReport,
    },
    /// Conflicting tracks require user picks before continuing.
    Conflicts {
        state: Box<MergeState>,
        report: MergeReport,
    },
}

impl Repo {
    /// Finds the lowest common ancestor (merge base) of commits `ours` and `theirs`
    /// across both `parent` and `merge_parent` links. Cycle-safe.
    ///
    /// Handles identical heads, fast-forward (`ours` is ancestor of `theirs`),
    /// already-up-to-date (`theirs` is ancestor of `ours`), crisscross merges
    /// (eliminates dominated common ancestors and breaks ties deterministically),
    /// and disjoint histories (`RepoError::NoCommonAncestor`).
    pub fn find_lca(&self, ours: &ObjectId, theirs: &ObjectId) -> Result<ObjectId, RepoError> {
        if ours == theirs {
            // Confirm the commit exists in the store.
            let _ = self.read_commit(ours)?;
            return Ok(*ours);
        }

        let mut commits: HashMap<ObjectId, Commit> = HashMap::new();
        let ours_ancestors = self.bfs_ancestors(*ours, &mut commits)?;
        if ours_ancestors.contains_key(theirs) {
            return Ok(*theirs);
        }

        let theirs_ancestors = self.bfs_ancestors(*theirs, &mut commits)?;
        if theirs_ancestors.contains_key(ours) {
            return Ok(*ours);
        }

        let common: Vec<ObjectId> = ours_ancestors
            .keys()
            .filter(|id| theirs_ancestors.contains_key(*id))
            .copied()
            .collect();
        if common.is_empty() {
            return Err(RepoError::NoCommonAncestor);
        }

        // Eliminate every common ancestor that is a strict ancestor of another
        // common ancestor so only maximal (lowest / most recent) merge bases remain.
        let mut dominated: HashSet<ObjectId> = HashSet::new();
        let mut queue: VecDeque<ObjectId> = VecDeque::new();
        for id in &common {
            if let Some(commit) = commits.get(id) {
                for parent in commit.parent.into_iter().chain(commit.merge_parent) {
                    if dominated.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        while let Some(id) = queue.pop_front() {
            if let Some(commit) = commits.get(&id) {
                for parent in commit.parent.into_iter().chain(commit.merge_parent) {
                    if dominated.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }

        let mut candidates: Vec<ObjectId> = common
            .iter()
            .copied()
            .filter(|id| !dominated.contains(id))
            .collect();
        if candidates.is_empty() {
            // Only reachable if a corrupt cycle exists among common ancestors.
            candidates = common;
        }

        // Deterministic tie-breaking for crisscross merges:
        // 1. Smallest combined distance from both heads
        // 2. Smallest max distance from either head
        // 3. Newest commit timestamp
        // 4. Lexicographic ObjectId
        candidates.sort_by(|a, b| {
            let da_o = ours_ancestors[a];
            let da_t = theirs_ancestors[a];
            let db_o = ours_ancestors[b];
            let db_t = theirs_ancestors[b];
            let a_at = commits.get(a).map_or(i64::MIN, |c| c.at);
            let b_at = commits.get(b).map_or(i64::MIN, |c| c.at);
            (da_o + da_t)
                .cmp(&(db_o + db_t))
                .then_with(|| da_o.max(da_t).cmp(&db_o.max(db_t)))
                .then_with(|| b_at.cmp(&a_at))
                .then_with(|| a.cmp(b))
        });

        Ok(candidates[0])
    }

    /// Breadth-first traversal of all ancestors of `start` (including `start` at
    /// distance 0) across both `parent` and `merge_parent`, caching loaded commits.
    /// Cycle-safe via the `distances` map.
    fn bfs_ancestors(
        &self,
        start: ObjectId,
        commits: &mut HashMap<ObjectId, Commit>,
    ) -> Result<HashMap<ObjectId, usize>, RepoError> {
        let mut distances = HashMap::new();
        let mut queue = VecDeque::new();
        distances.insert(start, 0usize);
        queue.push_back(start);

        while let Some(id) = queue.pop_front() {
            let dist = distances[&id];
            if let std::collections::hash_map::Entry::Vacant(slot) = commits.entry(id) {
                let commit = self.read_commit(&id)?;
                slot.insert(commit);
            }
            let parents: Vec<ObjectId> = {
                let commit = &commits[&id];
                commit
                    .parent
                    .into_iter()
                    .chain(commit.merge_parent)
                    .collect()
            };
            for parent in parents {
                if let std::collections::hash_map::Entry::Vacant(slot) = distances.entry(parent) {
                    slot.insert(dist + 1);
                    queue.push_back(parent);
                }
            }
        }
        Ok(distances)
    }

    /// Reads the persisted `.dit/MERGE_STATE` if a merge is currently paused on
    /// conflicts, or `None` when idle.
    pub fn merge_state(&self) -> Result<Option<MergeState>, RepoError> {
        self.read_state_file(MERGE_STATE_FILE)
    }

    /// Reads a JSON operation state file from `.dit/`, or `None` when absent.
    pub(super) fn read_state_file<T: DeserializeOwned>(
        &self,
        file_name: &str,
    ) -> Result<Option<T>, RepoError> {
        let Some(text) = read_optional(&self.dit_dir().join(file_name))? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&text).map_err(json_error)?))
    }

    /// Atomically writes a pretty-printed JSON operation state file inside `.dit/`.
    pub(super) fn write_state_file_unlocked<T: Serialize>(
        &self,
        file_name: &str,
        state: &T,
    ) -> Result<(), RepoError> {
        let bytes = serde_json::to_vec_pretty(state).map_err(json_error)?;
        atomic_write(&self.dit_dir().join(file_name), &bytes)
    }

    /// Shared 13-step entry preamble for [`Repo::merge`] and [`Repo::rebase`].
    pub(super) fn prepare_branch_op_unlocked(
        &self,
        set_id: &str,
        target_branch: &str,
        other_branch: &str,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<BranchOpPrep, RepoError> {
        check_set_id(set_id)?;
        check_branch_name(target_branch)?;
        check_branch_name(other_branch)?;
        self.check_no_operation_in_progress()?;

        let (target_branch, target_file) = self.resolve_branch_unlocked(set_id, target_branch)?;
        let (other_branch, _) = self.resolve_branch_unlocked(set_id, other_branch)?;
        if target_branch.eq_ignore_ascii_case(&other_branch) {
            return Err(RepoError::SameBranch(target_branch));
        }
        if is_open(&target_file) {
            return Err(RepoError::FileOpenInDaw { path: target_file });
        }

        let target_head = self
            .read_ref(set_id, &target_branch)?
            .ok_or_else(|| RepoError::BranchHasNoCommits(target_branch.clone()))?;
        let other_head = self
            .read_ref(set_id, &other_branch)?
            .ok_or_else(|| RepoError::BranchHasNoCommits(other_branch.clone()))?;
        let target_commit = self.read_commit(&target_head)?;
        self.check_working_clean(set_id, &target_branch, &target_commit, &target_file)?;

        let lca = self.find_lca(&target_head, &other_head)?;
        if lca == other_head {
            return Ok(BranchOpPrep::UpToDate { head: target_head });
        }
        if lca == target_head {
            self.fast_forward_branch_unlocked(set_id, &target_branch, &target_file, &other_head)?;
            return Ok(BranchOpPrep::FastForward { head: other_head });
        }
        Ok(BranchOpPrep::Diverged(Box::new(BranchOpDiverged {
            target_branch,
            other_branch,
            target_file,
            target_head,
            other_head,
            target_commit,
            lca,
        })))
    }

    /// Shared continue preflight for paused merge/rebase operations.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn preflight_continue_unlocked(
        &self,
        operation: &str,
        set_id: &str,
        target_branch: &str,
        expected_head: ObjectId,
        expected_log_len: Option<usize>,
        expected_fingerprint: Option<&str>,
        conflicts: &[TrackConflict],
        persisted_picks: &BTreeMap<String, TrackPick>,
        picks_override: Option<&BTreeMap<String, TrackPick>>,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<(String, PathBuf, BTreeMap<String, TrackPick>), RepoError> {
        let (target_branch, target_file) = self.resolve_branch_unlocked(set_id, target_branch)?;
        if is_open(&target_file) {
            return Err(RepoError::FileOpenInDaw { path: target_file });
        }
        self.check_paused_state_fresh(
            operation,
            set_id,
            &target_branch,
            expected_head,
            expected_log_len,
            expected_fingerprint,
            &target_file,
        )?;
        let picks = merge_picks_with_override(conflicts, persisted_picks, picks_override)?;
        Ok((target_branch, target_file, picks))
    }

    /// Merges `source_branch` into `target_branch` on `set_id` under `.dit/lock`.
    ///
    /// Refuses immediately with [`RepoError::FileOpenInDaw`] before touching disk
    /// when `is_open` reports the target working file is held open by the DAW.
    /// Fast-forwards when `target_branch` is an ancestor of `source_branch`,
    /// performs a 3-way DAW document merge otherwise, creating a two-parent
    /// merge commit on clean resolution or persisting `.dit/MERGE_STATE` without
    /// overwriting the working file on conflicts.
    pub fn merge(
        &self,
        set_id: &str,
        target_branch: &str,
        source_branch: &str,
        author: &str,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<MergeResult, RepoError> {
        let _lock = self.lock()?;
        let prep =
            match self.prepare_branch_op_unlocked(set_id, target_branch, source_branch, is_open)? {
                BranchOpPrep::UpToDate { head } => return Ok(MergeResult::UpToDate { head }),
                BranchOpPrep::FastForward { head } => return Ok(MergeResult::FastForward { head }),
                BranchOpPrep::Diverged(prep) => prep,
            };

        let base_xml = self.materialise_commit_xml(&prep.lca)?;
        let ours_xml = self.materialise_commit_xml(&prep.target_head)?;
        let theirs_xml = self.materialise_commit_xml(&prep.other_head)?;

        let empty_picks = BTreeMap::new();
        match self
            .daw
            .merge_documents(&base_xml, &ours_xml, &theirs_xml, &empty_picks)?
        {
            MergeOutcome::Clean { document, report } => {
                let commit_id = self.finish_merge_commit_unlocked(
                    set_id,
                    &prep.target_branch,
                    &prep.other_branch,
                    &prep.target_file,
                    prep.target_head,
                    prep.other_head,
                    &prep.target_commit,
                    author,
                    &document,
                )?;
                Ok(MergeResult::Merged {
                    commit: commit_id,
                    report,
                })
            }
            MergeOutcome::Conflicts { conflicts, report } => {
                let original_log_len = Some(self.log(set_id, &prep.target_branch)?.len());
                let working_file_fingerprint = working_file_fingerprint(&prep.target_file)?;
                let state = MergeState {
                    set_id: set_id.to_string(),
                    target_branch: prep.target_branch,
                    source_branch: prep.other_branch,
                    base_commit: prep.lca,
                    ours_commit: prep.target_head,
                    theirs_commit: prep.other_head,
                    original_log_len,
                    working_file_fingerprint,
                    conflicts,
                    picks: BTreeMap::new(),
                    author: author.to_string(),
                };
                self.write_merge_state_unlocked(&state)?;
                Ok(MergeResult::Conflicts {
                    state: Box::new(state),
                    report,
                })
            }
        }
    }

    /// Records a user's `Ours`/`Theirs` pick for `conflict_key` in `.dit/MERGE_STATE`.
    pub fn merge_pick(&self, conflict_key: &str, pick: TrackPick) -> Result<MergeState, RepoError> {
        let _lock = self.lock()?;
        let mut state = self.merge_state()?.ok_or(RepoError::NoMergeInProgress)?;
        record_conflict_pick(&state.conflicts, &mut state.picks, conflict_key, pick)?;
        self.write_merge_state_unlocked(&state)?;
        Ok(state)
    }

    /// Continues a paused merge after all conflicts have picks (merging any
    /// `picks_override` on top of persisted picks), re-running `Daw::merge_documents`,
    /// writing the merged set atomically, creating the two-parent merge commit,
    /// and removing `.dit/MERGE_STATE`.
    pub fn merge_continue(
        &self,
        picks_override: Option<&BTreeMap<String, TrackPick>>,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<MergeResult, RepoError> {
        let _lock = self.lock()?;
        let mut state = self.merge_state()?.ok_or(RepoError::NoMergeInProgress)?;
        let (target_branch, target_file, picks) = self.preflight_continue_unlocked(
            "continue merge",
            &state.set_id,
            &state.target_branch,
            state.ours_commit,
            state.original_log_len,
            state.working_file_fingerprint.as_deref(),
            &state.conflicts,
            &state.picks,
            picks_override,
            is_open,
        )?;
        let base_xml = self.materialise_commit_xml(&state.base_commit)?;
        let ours_xml = self.materialise_commit_xml(&state.ours_commit)?;
        let theirs_xml = self.materialise_commit_xml(&state.theirs_commit)?;

        match self
            .daw
            .merge_documents(&base_xml, &ours_xml, &theirs_xml, &picks)?
        {
            MergeOutcome::Clean { document, report } => {
                let ours_commit = self.read_commit(&state.ours_commit)?;
                let commit_id = self.finish_merge_commit_unlocked(
                    &state.set_id,
                    &target_branch,
                    &state.source_branch,
                    &target_file,
                    state.ours_commit,
                    state.theirs_commit,
                    &ours_commit,
                    &state.author,
                    &document,
                )?;
                Ok(MergeResult::Merged {
                    commit: commit_id,
                    report,
                })
            }
            MergeOutcome::Conflicts { conflicts, report } => {
                state.conflicts = conflicts;
                state.picks = picks;
                self.write_merge_state_unlocked(&state)?;
                Ok(MergeResult::Conflicts {
                    state: Box::new(state),
                    report,
                })
            }
        }
    }

    /// Aborts an in-progress merge by removing `.dit/MERGE_STATE`, leaving the
    /// target branch ref and working file completely untouched. Refuses when
    /// `is_open` reports the target file is open in the DAW.
    pub fn merge_abort(&self, is_open: impl Fn(&Path) -> bool) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        let state = self.merge_state()?.ok_or(RepoError::NoMergeInProgress)?;
        let (_, target_file) = self.resolve_branch_unlocked(&state.set_id, &state.target_branch)?;
        if is_open(&target_file) {
            return Err(RepoError::FileOpenInDaw { path: target_file });
        }
        remove_if_exists(&self.dit_dir().join(MERGE_STATE_FILE))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_merge_commit_unlocked(
        &self,
        set_id: &str,
        target_branch: &str,
        source_branch: &str,
        target_file: &Path,
        ours_head: ObjectId,
        theirs_head: ObjectId,
        ours_commit: &Commit,
        author: &str,
        document: &[u8],
    ) -> Result<ObjectId, RepoError> {
        let encoded = self.daw.encode(document)?;
        atomic_write(target_file, &encoded)?;
        let modified = file_modified_millis(target_file);
        let save_id =
            self.record_document_save_unlocked(set_id, target_branch, document, modified)?;
        let commit = Commit {
            set_id: set_id.to_string(),
            branch: target_branch.to_string(),
            save: save_id,
            parent: Some(ours_head),
            merge_parent: Some(theirs_head),
            message: format!("Merge branch '{source_branch}' into {target_branch}"),
            author: author.to_string(),
            kind: CommitKind::User,
            at: monotonic_timestamp(Some(ours_commit.at)),
        };
        let commit_id = self.store_commit_unlocked(&commit)?;
        self.write_ref_unlocked(set_id, target_branch, &commit_id)?;
        remove_if_exists(&self.dit_dir().join(MERGE_STATE_FILE))?;
        Ok(commit_id)
    }

    fn write_merge_state_unlocked(&self, state: &MergeState) -> Result<(), RepoError> {
        self.write_state_file_unlocked(MERGE_STATE_FILE, state)
    }

    /// Fails with [`RepoError::MergeInProgress`] or [`RepoError::RebaseInProgress`]
    /// if a merge or rebase state file already exists in `.dit/`.
    pub fn check_no_operation_in_progress(&self) -> Result<(), RepoError> {
        let dit = self.dit_dir();
        if dit.join(MERGE_STATE_FILE).exists() {
            return Err(RepoError::MergeInProgress);
        }
        if dit.join(REBASE_STATE_FILE).exists() {
            return Err(RepoError::RebaseInProgress);
        }
        Ok(())
    }

    /// Verifies that the target branch head, save log length, and working file
    /// on disk still match the state recorded when a merge or rebase paused so
    /// continuing or aborting never clobbers intervening edits or commits.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_paused_state_fresh(
        &self,
        operation: &str,
        set_id: &str,
        target_branch: &str,
        expected_head: ObjectId,
        expected_log_len: Option<usize>,
        expected_fingerprint: Option<&str>,
        target_file: &Path,
    ) -> Result<(), RepoError> {
        let current_head = self.read_ref(set_id, target_branch)?;
        if current_head != Some(expected_head) {
            return Err(RepoError::OperationStateStale {
                operation: operation.to_string(),
                branch: target_branch.to_string(),
                reason: "branch head changed since the operation paused".to_string(),
            });
        }
        if let Some(expected_len) = expected_log_len {
            let current_len = self.log(set_id, target_branch)?.len();
            if current_len != expected_len {
                return Err(RepoError::OperationStateStale {
                    operation: operation.to_string(),
                    branch: target_branch.to_string(),
                    reason: "saves were recorded on the branch since the operation paused"
                        .to_string(),
                });
            }
        }
        if let Some(expected_fp) = expected_fingerprint {
            let current_fp = working_file_fingerprint(target_file)?;
            if current_fp.as_deref() != Some(expected_fp) {
                return Err(RepoError::OperationStateStale {
                    operation: operation.to_string(),
                    branch: target_branch.to_string(),
                    reason: "working file changed on disk since the operation paused".to_string(),
                });
            }
        }
        let expected_commit = self.read_commit(&expected_head)?;
        self.check_working_clean(set_id, target_branch, &expected_commit, target_file)
            .map_err(|err| match err {
                RepoError::UncommittedChanges { branch } => RepoError::OperationStateStale {
                    operation: operation.to_string(),
                    branch,
                    reason: "working file has uncommitted changes since the operation paused"
                        .to_string(),
                },
                other => other,
            })?;
        Ok(())
    }

    /// Resolves `(set_id, branch)` against `sets.toml` (matching `main`
    /// case-insensitively and other branches exact-then-case-insensitive),
    /// returning the stored branch name and its absolute working file path.
    pub(super) fn resolve_branch_unlocked(
        &self,
        set_id: &str,
        branch: &str,
    ) -> Result<(String, PathBuf), RepoError> {
        let sets = self.read_sets()?;
        let main_rel = sets
            .sets
            .get(set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(set_id)))?;
        if branch.eq_ignore_ascii_case(MAIN_BRANCH) {
            return Ok((MAIN_BRANCH.to_string(), self.root.join(main_rel)));
        }
        let branches = sets
            .branches
            .get(set_id)
            .ok_or_else(|| RepoError::BranchNotFound(branch.to_string()))?;
        if let Some(rel) = branches.get(branch) {
            return Ok((branch.to_string(), self.root.join(rel)));
        }
        let folded = branch.to_lowercase();
        let (stored_name, rel) = branches
            .iter()
            .find(|(key, _)| key.to_lowercase() == folded)
            .ok_or_else(|| RepoError::BranchNotFound(branch.to_string()))?;
        Ok((stored_name.clone(), self.root.join(rel)))
    }

    /// Refuses with [`RepoError::UncommittedChanges`] when `branch` has recorded
    /// uncommitted saves or unrecorded edits on disk relative to `head_commit`.
    pub(crate) fn check_working_clean(
        &self,
        set_id: &str,
        branch: &str,
        head_commit: &Commit,
        working_file: &Path,
    ) -> Result<(), RepoError> {
        if self.working_changed(set_id, branch)? {
            return Err(RepoError::UncommittedChanges {
                branch: branch.to_string(),
            });
        }
        if !working_file.exists() {
            return Ok(());
        }
        let head_save = self.read_save(&head_commit.save)?;
        let latest_save = self
            .log(set_id, branch)?
            .pop()
            .map(|id| self.read_save(&id))
            .transpose()?;
        let bytes = fs::read(working_file).map_err(io_error)?;

        if let Some(raw_id) = &head_save.raw {
            let expected = self.store.read_leaf(raw_id)?;
            if bytes != expected {
                return Err(RepoError::UncommittedChanges {
                    branch: branch.to_string(),
                });
            }
            return Ok(());
        }

        let xml = self
            .daw
            .decode(&bytes)
            .map_err(|_| RepoError::UncommittedChanges {
                branch: branch.to_string(),
            })?;
        let actual_hash = hex::encode(Sha256::digest(&xml));
        let matches_head = head_save.xml_hash.as_deref() == Some(actual_hash.as_str());
        let matches_latest = latest_save
            .as_ref()
            .is_some_and(|save| save.xml_hash.as_deref() == Some(actual_hash.as_str()));
        if !matches_head && !matches_latest {
            return Err(RepoError::UncommittedChanges {
                branch: branch.to_string(),
            });
        }
        Ok(())
    }

    /// Reads and materialises the XML document of a commit's save.
    pub(super) fn materialise_commit_xml(
        &self,
        commit_id: &ObjectId,
    ) -> Result<Vec<u8>, RepoError> {
        let commit = self.read_commit(commit_id)?;
        let save = self.read_save(&commit.save)?;
        self.materialise_xml(&save)
    }

    /// Records a document XML state as a fresh save in `.dit/objects/` and appends
    /// it to `branch`'s log. Caller holds `.dit/lock`. Ensures `file_updated_at`
    /// is strictly later than every existing save on `branch` so the save id is
    /// unique and preserves monotonic log ordering.
    pub(super) fn record_document_save_unlocked(
        &self,
        set_id: &str,
        branch: &str,
        xml: &[u8],
        requested_at: i64,
    ) -> Result<ObjectId, RepoError> {
        let log = self.log(set_id, branch)?;
        let latest = log.last().map(|id| self.read_save(id)).transpose()?;
        let file_updated_at = self.next_save_timestamp(set_id, branch, requested_at)?;
        let (save_id, _) = self.store_document_save_unlocked(
            set_id,
            branch,
            xml,
            file_updated_at,
            latest.as_ref(),
        )?;
        self.append_log(set_id, branch, &save_id)?;
        Ok(save_id)
    }

    /// Stores a document XML state in `.dit/objects/` without touching any branch
    /// log yet. Caller holds `.dit/lock` and appends the returned save id to the
    /// branch log once the encompassing operation commits.
    pub(super) fn store_document_save_unlocked(
        &self,
        set_id: &str,
        branch: &str,
        xml: &[u8],
        file_updated_at: i64,
        previous: Option<&super::Save>,
    ) -> Result<(ObjectId, super::Save), RepoError> {
        let xml_hash = hex::encode(Sha256::digest(xml));
        let mut batch = self.store.batch();
        let mut cache = self.load_sample_cache();
        let state = FileState {
            xml,
            xml_hash,
            file_updated_at,
        };
        let stored = self.store_save(&mut batch, &mut cache, set_id, branch, state, previous)?;
        batch.finish()?;
        self.save_sample_cache(&cache)?;
        Ok(stored)
    }

    /// Fast-forwards `target_branch` to `target_head`: materialises `target_head`'s
    /// save to `target_file`, appends `target_head.save` to `target_branch`'s log
    /// (preserving `saves_since_commit == 0`), and updates the branch ref.
    /// Caller holds `.dit/lock`.
    pub(super) fn fast_forward_branch_unlocked(
        &self,
        set_id: &str,
        target_branch: &str,
        target_file: &Path,
        target_head: &ObjectId,
    ) -> Result<(), RepoError> {
        let target_commit = self.read_commit(target_head)?;
        let target_save = self.read_save(&target_commit.save)?;
        let bytes = self.materialise(&target_save)?;
        atomic_write(target_file, &bytes)?;
        let mut log = self.log(set_id, target_branch)?;
        if log.last() != Some(&target_commit.save) {
            log.push(target_commit.save);
            self.write_log(set_id, target_branch, &log)?;
        }
        self.write_ref_unlocked(set_id, target_branch, target_head)?;
        Ok(())
    }

    /// Picks a `file_updated_at` millisecond timestamp strictly greater than every
    /// save already recorded on `(set_id, branch)`.
    pub(super) fn next_save_timestamp(
        &self,
        set_id: &str,
        branch: &str,
        requested_at: i64,
    ) -> Result<i64, RepoError> {
        let max_existing = self
            .saves(set_id, branch)?
            .into_iter()
            .map(|save| save.file_updated_at)
            .max();
        Ok(match max_existing {
            Some(max_ts) if requested_at <= max_ts => max_ts + 1,
            _ => requested_at,
        })
    }
}

/// Returns the SHA-256 hex digest of `path`'s raw bytes, or `None` when the file
/// does not exist. Persisted in `MERGE_STATE` / `REBASE_STATE` so `continue` and
/// `abort` can detect intervening disk edits before writing.
pub(super) fn working_file_fingerprint(path: &Path) -> Result<Option<String>, RepoError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(hex::encode(Sha256::digest(&bytes)))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

/// Returns the file's mtime in epoch milliseconds, falling back to `SystemTime::now()`.
pub(super) fn file_modified_millis(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map_or_else(|_| epoch_millis(SystemTime::now()), epoch_millis)
}

/// Returns `now` in epoch milliseconds, bumped past `previous` when necessary so
/// commit timestamps stay strictly increasing even inside fast tests.
pub(super) fn monotonic_timestamp(previous: Option<i64>) -> i64 {
    let now = epoch_millis(SystemTime::now());
    match previous {
        Some(prev) if now <= prev => prev + 1,
        _ => now,
    }
}

/// Validates that `conflict_key` belongs to `conflicts` and records `pick` in `picks`.
pub(super) fn record_conflict_pick(
    conflicts: &[TrackConflict],
    picks: &mut BTreeMap<String, TrackPick>,
    conflict_key: &str,
    pick: TrackPick,
) -> Result<(), RepoError> {
    if !conflicts.iter().any(|c| c.key == conflict_key) {
        return Err(RepoError::UnknownConflictKey(conflict_key.to_string()));
    }
    picks.insert(conflict_key.to_string(), pick);
    Ok(())
}

/// Combines persisted picks with optional `picks_override`, validates every
/// override key belongs to `conflicts`, and verifies every conflict has a pick.
pub(super) fn merge_picks_with_override(
    conflicts: &[TrackConflict],
    persisted: &BTreeMap<String, TrackPick>,
    overrides: Option<&BTreeMap<String, TrackPick>>,
) -> Result<BTreeMap<String, TrackPick>, RepoError> {
    let mut combined = persisted.clone();
    if let Some(overrides) = overrides {
        for (key, pick) in overrides {
            if !conflicts.iter().any(|c| c.key == *key) {
                return Err(RepoError::UnknownConflictKey(key.clone()));
            }
            combined.insert(key.clone(), *pick);
        }
    }
    let missing: Vec<String> = conflicts
        .iter()
        .filter(|c| !combined.contains_key(&c.key))
        .map(|c| c.key.clone())
        .collect();
    if !missing.is_empty() {
        return Err(RepoError::UnresolvedConflicts { keys: missing });
    }
    Ok(combined)
}
