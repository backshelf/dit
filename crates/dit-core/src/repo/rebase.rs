//! Branch rebasing: replaying commits from a branch onto a new base one by one
//! via 3-way DAW document merge, with persisted conflict state
//! (`.dit/REBASE_STATE`), clean abort recovery, and Live-open guards.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::commit::Commit;
use super::merge::{
    BranchOpPrep, monotonic_timestamp, record_conflict_pick, working_file_fingerprint,
};
use super::refs::{atomic_write, remove_if_exists};
use super::save::epoch_millis;
use super::{Repo, RepoError};
use crate::merge::{MergeOutcome, MergeReport, TrackConflict, TrackPick};
use crate::store::ObjectId;

/// File name inside `.dit/` holding an in-progress rebase's replay state.
pub(super) const REBASE_STATE_FILE: &str = "REBASE_STATE";

/// Persisted state of an in-progress rebase paused on a conflicting commit
/// (`.dit/REBASE_STATE`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebaseState {
    pub set_id: String,
    pub target_branch: String,
    pub onto_branch: String,
    pub original_head: ObjectId,
    #[serde(default)]
    pub original_log_len: usize,
    /// SHA-256 hex digest of the target working file when the rebase paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_file_fingerprint: Option<String>,
    pub onto_commit: ObjectId,
    pub current_head: ObjectId,
    pub current_commit: ObjectId,
    /// Commits still queued after `current_commit`, in oldest-first replay order.
    pub remaining_commits: Vec<ObjectId>,
    /// Replayed commits already created during this rebase, in replay order.
    #[serde(default)]
    pub replayed_commits: Vec<ObjectId>,
    pub conflicts: Vec<TrackConflict>,
    pub picks: BTreeMap<String, TrackPick>,
    pub author: String,
}

/// Outcome of [`Repo::rebase`] or [`Repo::rebase_continue`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum RebaseResult {
    /// `onto_branch` is already an ancestor of `target_branch`.
    UpToDate { head: ObjectId },
    /// `target_branch` was an ancestor of `onto_branch` and fast-forwarded cleanly.
    FastForward { head: ObjectId },
    /// Every commit replayed cleanly onto `onto_branch`.
    Rebased {
        head: ObjectId,
        replayed: Vec<ObjectId>,
    },
    /// Replaying a commit produced track conflicts; `.dit/REBASE_STATE` was persisted.
    Conflicts {
        state: Box<RebaseState>,
        report: MergeReport,
    },
}

struct ReplayContext {
    set_id: String,
    target_branch: String,
    onto_branch: String,
    original_head: ObjectId,
    original_log_len: usize,
    working_file_fingerprint: Option<String>,
    onto_commit: ObjectId,
    current_head: ObjectId,
    replayed_commits: Vec<ObjectId>,
    author: String,
}

impl Repo {
    /// Reads the persisted `.dit/REBASE_STATE` if a rebase is currently paused on
    /// conflicts, or `None` when idle.
    pub fn rebase_state(&self) -> Result<Option<RebaseState>, RepoError> {
        self.read_state_file(REBASE_STATE_FILE)
    }

    /// Rebases `target_branch` onto `onto_branch` on `set_id` under `.dit/lock`.
    ///
    /// Refuses immediately with [`RepoError::FileOpenInDaw`] before touching disk
    /// when `is_open` reports the target working file is open in the DAW.
    /// Replays each commit on `target_branch` since `LCA(target, onto)` in
    /// oldest-first order (refusing merge commits with
    /// [`RepoError::CannotRebaseMergeCommit`]). On a conflict, persists
    /// `.dit/REBASE_STATE` without overwriting the working file.
    pub fn rebase(
        &self,
        set_id: &str,
        target_branch: &str,
        onto_branch: &str,
        author: &str,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<RebaseResult, RepoError> {
        let _lock = self.lock()?;
        let prep =
            match self.prepare_branch_op_unlocked(set_id, target_branch, onto_branch, is_open)? {
                BranchOpPrep::UpToDate { head } => return Ok(RebaseResult::UpToDate { head }),
                BranchOpPrep::FastForward { head } => {
                    return Ok(RebaseResult::FastForward { head });
                }
                BranchOpPrep::Diverged(prep) => prep,
            };

        let queue = self.commits_since_lca(prep.target_head, prep.lca)?;
        let original_log_len = self.log(set_id, &prep.target_branch)?.len();
        let working_file_fingerprint = working_file_fingerprint(&prep.target_file)?;
        let ctx = ReplayContext {
            set_id: set_id.to_string(),
            target_branch: prep.target_branch,
            onto_branch: prep.other_branch,
            original_head: prep.target_head,
            original_log_len,
            working_file_fingerprint,
            onto_commit: prep.other_head,
            current_head: prep.other_head,
            replayed_commits: Vec::new(),
            author: author.to_string(),
        };

        self.replay_queue_unlocked(ctx, queue, None, &prep.target_file)
    }

    /// Records, after `branch` was rebased onto `onto`, that the remote holds `onto` and everything before it, so the
    /// next push sends the replayed commits alone. `onto` is a commit the remote has on `branch`: its remote ref.
    ///
    /// `onto`'s save also goes into the branch's log ahead of the replayed ones, where a pull would have put it. A
    /// push takes a commit's saves to be those logged after its parent's, so without that entry the first replayed
    /// commit would claim the whole log, whose older saves a cloned repo holds no content for.
    pub fn rebased_onto_remote(
        &self,
        set_id: &str,
        branch: &str,
        onto: ObjectId,
    ) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        let onto_save = self.read_commit(&onto)?.save;
        let mut replayed = HashSet::new();
        let mut current = self.read_ref(set_id, branch)?;
        while let Some(id) = current.filter(|id| *id != onto) {
            let commit = self.read_commit(&id)?;
            replayed.insert(commit.save);
            current = commit.parent;
        }
        let mut log = self.log(set_id, branch)?;
        if !log.contains(&onto_save) {
            let at = log
                .iter()
                .position(|save| replayed.contains(save))
                .unwrap_or(log.len());
            log.insert(at, onto_save);
            self.write_log(set_id, branch, &log)?;
        }
        if let Some(mut pushed) = self.pushed(set_id)?
            && let Some(state) = pushed.branches.get_mut(branch)
        {
            state.commit = Some(onto);
            state.lineage = Some(onto);
            state.samples = state.samples.map(|_| onto);
            if !state.saves.contains(&onto_save) {
                state.saves.push(onto_save);
            }
            self.write_pushed_unlocked(set_id, &pushed)?;
        }
        Ok(())
    }

    /// Records a user's `Ours`/`Theirs` pick for `conflict_key` in `.dit/REBASE_STATE`.
    pub fn rebase_pick(
        &self,
        conflict_key: &str,
        pick: TrackPick,
    ) -> Result<RebaseState, RepoError> {
        let _lock = self.lock()?;
        let mut state = self.rebase_state()?.ok_or(RepoError::NoRebaseInProgress)?;
        record_conflict_pick(&state.conflicts, &mut state.picks, conflict_key, pick)?;
        self.write_rebase_state_unlocked(&state)?;
        Ok(state)
    }

    /// Continues a paused rebase after all conflicts on the current commit have
    /// picks (merging any `picks_override` on top of persisted picks), replaying
    /// the current commit and any remaining commits in the queue.
    pub fn rebase_continue(
        &self,
        picks_override: Option<&BTreeMap<String, TrackPick>>,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<RebaseResult, RepoError> {
        let _lock = self.lock()?;
        let state = self.rebase_state()?.ok_or(RepoError::NoRebaseInProgress)?;
        let (target_branch, target_file, first_picks) = self.preflight_continue_unlocked(
            "continue rebase",
            &state.set_id,
            &state.target_branch,
            state.original_head,
            Some(state.original_log_len),
            state.working_file_fingerprint.as_deref(),
            &state.conflicts,
            &state.picks,
            picks_override,
            is_open,
        )?;
        let mut queue = Vec::with_capacity(1 + state.remaining_commits.len());
        queue.push(state.current_commit);
        queue.extend(state.remaining_commits);

        let ctx = ReplayContext {
            set_id: state.set_id,
            target_branch,
            onto_branch: state.onto_branch,
            original_head: state.original_head,
            original_log_len: state.original_log_len,
            working_file_fingerprint: state.working_file_fingerprint,
            onto_commit: state.onto_commit,
            current_head: state.current_head,
            replayed_commits: state.replayed_commits,
            author: state.author,
        };

        self.replay_queue_unlocked(ctx, queue, Some(first_picks), &target_file)
    }

    /// Aborts an in-progress rebase: verifies that the branch head, save log,
    /// and working file have not been modified since the rebase paused, restores
    /// `target_branch`'s ref, save log, and working file back to `original_head`,
    /// then removes `.dit/REBASE_STATE`. Refuses immediately with
    /// [`RepoError::FileOpenInDaw`] when `is_open` reports the target file is
    /// open in the DAW, and [`RepoError::OperationStateStale`] when intervening
    /// edits or commits would be clobbered.
    pub fn rebase_abort(&self, is_open: impl Fn(&Path) -> bool) -> Result<ObjectId, RepoError> {
        self.rebase_abort_inner(is_open, false)
    }

    /// Force-aborts an in-progress rebase even if the branch head, save log, or
    /// working file changed since the rebase paused, restoring `original_head`
    /// and removing `.dit/REBASE_STATE`. Still refuses when `is_open` reports
    /// the target file is open in the DAW.
    pub fn rebase_abort_force(
        &self,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<ObjectId, RepoError> {
        self.rebase_abort_inner(is_open, true)
    }

    fn rebase_abort_inner(
        &self,
        is_open: impl Fn(&Path) -> bool,
        force: bool,
    ) -> Result<ObjectId, RepoError> {
        let _lock = self.lock()?;
        let state = self.rebase_state()?.ok_or(RepoError::NoRebaseInProgress)?;
        let (target_branch, target_file) =
            self.resolve_branch_unlocked(&state.set_id, &state.target_branch)?;
        if is_open(&target_file) {
            return Err(RepoError::FileOpenInDaw { path: target_file });
        }
        if !force {
            self.check_paused_state_fresh(
                "abort rebase",
                &state.set_id,
                &target_branch,
                state.original_head,
                Some(state.original_log_len),
                state.working_file_fingerprint.as_deref(),
                &target_file,
            )?;
        }

        let original_commit = self.read_commit(&state.original_head)?;
        let original_save = self.read_save(&original_commit.save)?;
        let original_bytes = self.materialise(&original_save)?;
        atomic_write(&target_file, &original_bytes)?;
        self.write_ref_unlocked(&state.set_id, &target_branch, &state.original_head)?;

        let mut log = self.log(&state.set_id, &target_branch)?;
        if log.len() > state.original_log_len {
            log.truncate(state.original_log_len);
            self.write_log(&state.set_id, &target_branch, &log)?;
        }

        remove_if_exists(&self.dit_dir().join(REBASE_STATE_FILE))?;
        Ok(state.original_head)
    }

    /// Walks first-parent links from `target_head` back to `lca` (exclusive) and
    /// returns the commits in oldest-first replay order. Refuses merge commits.
    fn commits_since_lca(
        &self,
        target_head: ObjectId,
        lca: ObjectId,
    ) -> Result<Vec<ObjectId>, RepoError> {
        let mut commits = Vec::new();
        let mut visited = HashSet::new();
        let mut current = target_head;
        while current != lca {
            if !visited.insert(current) {
                return Err(RepoError::NoCommonAncestor);
            }
            let commit = self.read_commit(&current)?;
            if commit.merge_parent.is_some() {
                return Err(RepoError::CannotRebaseMergeCommit(current));
            }
            commits.push(current);
            current = commit.parent.ok_or(RepoError::NoCommonAncestor)?;
        }
        commits.reverse();
        Ok(commits)
    }

    fn replay_queue_unlocked(
        &self,
        mut ctx: ReplayContext,
        queue: Vec<ObjectId>,
        mut first_picks: Option<BTreeMap<String, TrackPick>>,
        target_file: &Path,
    ) -> Result<RebaseResult, RepoError> {
        let empty_picks = BTreeMap::new();
        let mut last_document: Option<Vec<u8>> = None;
        let mut last_save = match ctx.replayed_commits.last() {
            Some(id) => Some(self.read_save(&self.read_commit(id)?.save)?),
            None => self
                .log(&ctx.set_id, &ctx.target_branch)?
                .last()
                .map(|id| self.read_save(id))
                .transpose()?,
        };
        let mut last_save_at = self.next_save_timestamp(
            &ctx.set_id,
            &ctx.target_branch,
            epoch_millis(SystemTime::now()),
        )? - 1;
        if let Some(save) = &last_save {
            last_save_at = last_save_at.max(save.file_updated_at);
        }

        for (index, commit_id) in queue.iter().copied().enumerate() {
            let commit = self.read_commit(&commit_id)?;
            let base_id = commit.parent.ok_or(RepoError::NoCommonAncestor)?;
            let base_xml = self.materialise_commit_xml(&base_id)?;
            let ours_xml = self.materialise_commit_xml(&ctx.current_head)?;
            let theirs_xml = self.materialise_commit_xml(&commit_id)?;

            let picks_for_step = first_picks.take();
            let picks_ref = picks_for_step.as_ref().unwrap_or(&empty_picks);

            match self
                .daw
                .merge_documents(&base_xml, &ours_xml, &theirs_xml, picks_ref)?
            {
                MergeOutcome::Clean { document, .. } => {
                    let now_ms = epoch_millis(SystemTime::now());
                    let save_at = if now_ms <= last_save_at {
                        last_save_at + 1
                    } else {
                        now_ms
                    };
                    let (save_id, saved) = self.store_document_save_unlocked(
                        &ctx.set_id,
                        &ctx.target_branch,
                        &document,
                        save_at,
                        last_save.as_ref(),
                    )?;
                    last_save_at = saved.file_updated_at;
                    last_save = Some(saved);
                    let current_head_commit = self.read_commit(&ctx.current_head)?;
                    let author = if commit.author.is_empty() {
                        ctx.author.clone()
                    } else {
                        commit.author.clone()
                    };
                    let replayed = Commit {
                        set_id: ctx.set_id.clone(),
                        branch: ctx.target_branch.clone(),
                        save: save_id,
                        parent: Some(ctx.current_head),
                        merge_parent: None,
                        message: commit.message.clone(),
                        author,
                        kind: commit.kind,
                        at: monotonic_timestamp(Some(current_head_commit.at)),
                    };
                    let new_id = self.store_commit_unlocked(&replayed)?;
                    ctx.current_head = new_id;
                    ctx.replayed_commits.push(new_id);
                    last_document = Some(document);
                }
                MergeOutcome::Conflicts { conflicts, report } => {
                    let state = RebaseState {
                        set_id: ctx.set_id,
                        target_branch: ctx.target_branch,
                        onto_branch: ctx.onto_branch,
                        original_head: ctx.original_head,
                        original_log_len: ctx.original_log_len,
                        working_file_fingerprint: ctx.working_file_fingerprint,
                        onto_commit: ctx.onto_commit,
                        current_head: ctx.current_head,
                        current_commit: commit_id,
                        remaining_commits: queue[index + 1..].to_vec(),
                        replayed_commits: ctx.replayed_commits,
                        conflicts,
                        picks: picks_for_step.unwrap_or_default(),
                        author: ctx.author,
                    };
                    self.write_rebase_state_unlocked(&state)?;
                    return Ok(RebaseResult::Conflicts {
                        state: Box::new(state),
                        report,
                    });
                }
            }
        }

        let final_doc = match last_document {
            Some(doc) => doc,
            None => self.materialise_commit_xml(&ctx.current_head)?,
        };
        let encoded = self.daw.encode(&final_doc)?;
        atomic_write(target_file, &encoded)?;
        let mut log = self.log(&ctx.set_id, &ctx.target_branch)?;
        for commit_id in &ctx.replayed_commits {
            let save_id = self.read_commit(commit_id)?.save;
            if !log.contains(&save_id) {
                log.push(save_id);
            }
        }
        self.write_log(&ctx.set_id, &ctx.target_branch, &log)?;
        self.write_ref_unlocked(&ctx.set_id, &ctx.target_branch, &ctx.current_head)?;
        remove_if_exists(&self.dit_dir().join(REBASE_STATE_FILE))?;

        Ok(RebaseResult::Rebased {
            head: ctx.current_head,
            replayed: ctx.replayed_commits,
        })
    }

    fn write_rebase_state_unlocked(&self, state: &RebaseState) -> Result<(), RepoError> {
        self.write_state_file_unlocked(REBASE_STATE_FILE, state)
    }
}
