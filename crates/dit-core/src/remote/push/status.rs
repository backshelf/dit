//! Local pending-push accounting (saves, commits, and sample leaves).

use std::collections::HashSet;

use super::Pending;
use super::order::pending_commits;
use crate::repo::{HistoryEntry, MAIN_BRANCH, PushedSet, Repo, RepoError};
use crate::store::ObjectId;

/// What the next push would send, per branch, from local state alone: of the set `set` names, or of every set. On an
/// unbound repo, and for a set the bound hub repo has not adopted, everything is pending.
pub fn pending(repo: &Repo, set: Option<&str>) -> Result<Vec<Pending>, RepoError> {
    let binding = repo.remote_target()?.map(|target| target.binding_key());
    let sampling = repo
        .push_samples()?
        .is_some_and(|setting| setting.pushing());
    let mut pending = Vec::new();
    for set_id in repo.sets()?.into_keys() {
        if set.is_some_and(|set| set != set_id) {
            continue;
        }
        let pushed = match &binding {
            Some(binding) => repo.pushed_to(&set_id, binding)?.unwrap_or_default(),
            None => PushedSet::default(),
        };
        let branches = repo.branch_files(&set_id)?.into_keys();
        for branch in std::iter::once(MAIN_BRANCH.to_string()).chain(branches) {
            let state = pushed.branches.get(&branch);
            let recorded = state.and_then(|state| state.commit);
            let sent: HashSet<&ObjectId> = state.iter().flat_map(|state| &state.saves).collect();
            let history = repo.history(&set_id, &branch)?;
            let log = repo.log(&set_id, &branch)?;
            let saves = log.iter().filter(|id| !sent.contains(id)).count();
            let commits = pending_commits(&history, &branch, recorded).len();
            let samples = if sampling {
                pending_commits(&history, &branch, state.and_then(|state| state.samples))
                    .into_iter()
                    .filter(|entry| {
                        sample_leaves(entry)
                            .into_iter()
                            .any(|leaf| repo.store().contains(&leaf))
                    })
                    .count()
            } else {
                0
            };
            if saves > 0 || commits > 0 || samples > 0 {
                pending.push(Pending {
                    set_id: set_id.clone(),
                    branch,
                    saves,
                    commits,
                    samples,
                });
            }
        }
    }
    Ok(pending)
}

pub(super) fn sample_leaves(entry: &HistoryEntry) -> Vec<ObjectId> {
    let own = entry
        .saves
        .iter()
        .find(|(id, _)| *id == entry.commit.save)
        .map(|(_, save)| save);
    let mut seen = HashSet::new();
    own.into_iter()
        .flat_map(|save| &save.samples)
        .filter_map(|sample| sample.object)
        .filter(|object| seen.insert(*object))
        .collect()
}
