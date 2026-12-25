//! Topological branch ordering and prerequisite commit lineage pushes.

use std::collections::HashSet;

use super::super::backend::Remote as RemoteBackend;
use super::{
    Batching, BranchPush, LineageBatch, PushError, PushProgress, Run, SamplesPush, Shared,
    branch_state, commit_item, lineage_of, record_branch_push, send_run,
};
use crate::repo::{HistoryEntry, HistoryWalk, MAIN_BRANCH, PushedSet, Repo, RepoError};
use crate::store::ObjectId;

pub(super) fn branch_order(repo: &Repo, set_id: &str) -> Result<Vec<String>, PushError> {
    let others = repo.branch_files(set_id)?;
    let mut waiting = Vec::new();
    for branch in others.keys() {
        let fork = match fork_of(repo, set_id, branch)? {
            Some((fork_branch, _))
                if fork_branch == MAIN_BRANCH || others.contains_key(&fork_branch) =>
            {
                Some(fork_branch)
            }
            Some((fork_branch, fork_commit)) => {
                // Fork branch was deleted from `sets.toml`; verify the fork commit object is still
                // readable so `ensure_commit_pushed` can upload its lineage when needed.
                if repo.read_commit(&fork_commit).is_err() {
                    return Err(PushError::UnpushableFork {
                        branch: branch.clone(),
                        fork: fork_branch,
                    });
                }
                None
            }
            None => None,
        };
        waiting.push((branch.clone(), fork));
    }

    let mut order = vec![MAIN_BRANCH.to_string()];
    while !waiting.is_empty() {
        let ready = waiting.iter().position(|(_, fork)| {
            fork.as_ref()
                .is_none_or(|fork| order.iter().any(|done| done == fork))
        });
        let Some(ready) = ready else {
            let (branch, fork) = waiting.swap_remove(0);
            return Err(PushError::UnpushableFork {
                branch,
                fork: fork.expect("a waiting branch has a fork"),
            });
        };
        order.push(waiting.remove(ready).0);
    }
    Ok(order)
}

/// The branch and commit id that `branch` was checked out from: the first commit back from its head whose
/// `commit.branch` differs from `branch`. `None` for a branch whose lineage never leaves it. Cycle-safe.
fn fork_of(
    repo: &Repo,
    set_id: &str,
    branch: &str,
) -> Result<Option<(String, ObjectId)>, RepoError> {
    let mut visited = HashSet::new();
    let mut current = repo.read_ref(set_id, branch)?;
    while let Some(id) = current {
        if !visited.insert(id) {
            break;
        }
        let commit = repo.read_commit(&id)?;
        if commit.branch != branch {
            return Ok(Some((commit.branch, id)));
        }
        current = commit.parent;
    }
    Ok(None)
}

/// The commits of `history` the hub has not recorded on `branch`, oldest first: from the head back to the recorded
/// commit, skipping commits of other branches (such as a fast-forwarded head or the fork point, which go with their own
/// branch).
pub(super) fn pending_commits<'h>(
    history: &'h [HistoryEntry],
    branch: &str,
    recorded: Option<ObjectId>,
) -> Vec<&'h HistoryEntry> {
    let mut pending = history
        .iter()
        .take_while(|entry| Some(entry.id) != recorded)
        .filter(|entry| entry.commit.branch == branch)
        .collect::<Vec<_>>();
    pending.reverse();
    pending
}

pub(super) fn is_commit_pushed(
    repo: &Repo,
    pushed: &PushedSet,
    commit_id: &ObjectId,
) -> Result<bool, RepoError> {
    let target = repo.read_commit(commit_id)?;
    let Some(mut cursor) = pushed
        .branches
        .get(&target.branch)
        .and_then(|state| state.commit)
    else {
        return Ok(false);
    };
    let mut visited = HashSet::new();
    while visited.insert(cursor) {
        if cursor == *commit_id {
            return Ok(true);
        }
        let commit = repo.read_commit(&cursor)?;
        if commit.branch != target.branch {
            break;
        }
        match commit.parent {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    Ok(false)
}

/// Ensures `target_id` and every unpushed ancestor across both `parent` and
/// `merge_parent` links (with their saves, objects, commits, and lineage) are
/// uploaded to the hub before a merge commit that references `target_id`.
#[allow(clippy::too_many_arguments)]
pub(super) fn ensure_commit_pushed(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    pushed: &mut PushedSet,
    set_id: &str,
    target_id: ObjectId,
    batching: &Batching,
    shared: &mut Shared<'_>,
    extra_branches: &mut Vec<BranchPush>,
    visiting: &mut HashSet<ObjectId>,
) -> Result<(), PushError> {
    if !visiting.insert(target_id) || is_commit_pushed(repo, pushed, &target_id)? {
        return Ok(());
    }

    let mut walk = HistoryWalk::default();
    let target_commit = walk.read_commit(repo, &target_id)?.clone();
    let target_branch = target_commit.branch.clone();
    let recorded = pushed
        .branches
        .get(&target_branch)
        .and_then(|state| state.commit);

    let mut chain = Vec::new();
    let mut seen_chain = HashSet::new();
    let mut current = Some(target_id);
    let mut fork_parent = None;
    while let Some(id) = current {
        if Some(id) == recorded || !seen_chain.insert(id) {
            break;
        }
        let commit = walk.read_commit(repo, &id)?.clone();
        if commit.branch != target_branch {
            fork_parent = Some(id);
            break;
        }
        current = commit.parent;
        chain.push(repo.history_entry_with_walk(id, commit, &mut walk)?);
    }
    drop(walk);
    chain.reverse();

    if let Some(fork_id) = fork_parent
        && !is_commit_pushed(repo, pushed, &fork_id)?
    {
        ensure_commit_pushed(
            repo,
            remote,
            pushed,
            set_id,
            fork_id,
            batching,
            shared,
            extra_branches,
            visiting,
        )?;
    }

    let mut sub_push = BranchPush {
        set_id: set_id.to_string(),
        branch: target_branch.clone(),
        saves: 0,
        commits: 0,
        objects_stored: 0,
        objects_known: 0,
        objects_claimed: 0,
        segments: 0,
        lineage: 0,
        samples: SamplesPush::default(),
    };

    // Upload any saves needed by `chain` that have not yet been sent for `target_branch`.
    let mut sent: HashSet<ObjectId> = pushed
        .branches
        .get(&target_branch)
        .into_iter()
        .flat_map(|state| state.saves.iter().copied())
        .collect();
    let mut needed_saves = Vec::new();
    for entry in &chain {
        for (save_id, save) in &entry.saves {
            if sent.insert(*save_id) {
                needed_saves.push((*save_id, save.clone()));
            }
        }
    }
    let local_path = repo.root().to_string_lossy().into_owned();
    for (chunk_idx, chunk) in needed_saves.chunks(batching.saves.max(1)).enumerate() {
        shared.notify(PushProgress::Between)?;
        let send_paths = chunk_idx == 0;
        remote.push_saves(
            repo.store(),
            set_id,
            &target_branch,
            chunk,
            send_paths.then_some(local_path.as_str()),
            None,
        )?;
        let ids: Vec<ObjectId> = chunk.iter().map(|(id, _)| *id).collect();
        branch_state(pushed, &target_branch)
            .saves
            .extend_from_slice(&ids);
        repo.write_pushed(set_id, pushed)?;
        sub_push.saves += chunk.len();
    }

    let mut sub_run = Run::default();
    for entry in &chain {
        if let Some(mp) = entry.commit.merge_parent
            && !is_commit_pushed(repo, pushed, &mp)?
        {
            if !sub_run.commits.items.is_empty() {
                send_run(
                    repo,
                    remote,
                    pushed,
                    &mut sub_push,
                    &std::mem::take(&mut sub_run),
                    shared,
                )?;
            }
            ensure_commit_pushed(
                repo,
                remote,
                pushed,
                set_id,
                mp,
                batching,
                shared,
                extra_branches,
                visiting,
            )?;
        }
        let (item, objects) = commit_item(repo, entry, &mut shared.leaves, batching)?;
        if !sub_run.commits.fits(&item, objects.len(), batching) {
            send_run(
                repo,
                remote,
                pushed,
                &mut sub_push,
                &std::mem::take(&mut sub_run),
                shared,
            )?;
        }
        sub_run.add(item, objects);
    }
    if !sub_run.commits.items.is_empty() {
        send_run(repo, remote, pushed, &mut sub_push, &sub_run, shared)?;
    }

    // Also upload lineage for the pushed merge-parent chain so deleted merged
    // branches still get their Save and Commit objects linked on the remote.
    let lineage_cursor = branch_state(pushed, &target_branch).lineage;
    let start_idx = lineage_cursor
        .and_then(|cursor| chain.iter().position(|e| e.id == cursor).map(|i| i + 1))
        .unwrap_or(0);
    let mut lineage_batch = LineageBatch::default();
    for entry in &chain[start_idx..] {
        let (mut item, listed) = commit_item(repo, entry, &mut shared.leaves, batching)?;
        let lineage = lineage_of(entry);
        item.lineage_objects = lineage.iter().map(|(id, _)| *id).collect();
        if !lineage_batch.commits.fits(&item, listed.len(), batching) {
            lineage_batch.flush(repo, remote, pushed, &mut sub_push, shared)?;
        }
        lineage_batch.commits.add(item, listed.len());
        lineage_batch.objects.extend(lineage);
        lineage_batch.last = Some(entry.id);
    }
    lineage_batch.flush(repo, remote, pushed, &mut sub_push, shared)?;

    record_branch_push(extra_branches, sub_push);
    Ok(())
}
