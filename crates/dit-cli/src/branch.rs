//! `dit branch`: list, create, rename and delete local branches, syncing deletes and renames to the hub when bound.

use std::path::Path;

use dit_core::remote::{self, Instance, RemoteBackend, RemoteError};
use dit_core::{PendingHubOp, RemoteTarget, Repo, RepoError};
use serde::Serialize;

use crate::commands::{
    CliError, Scope, open, rel_path, resolve, resolve_prefix, resolve_set_and_branch, target,
    working_files,
};
use crate::context::Context;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchRow {
    pub name: String,
    pub head: Option<String>,
    pub save_count: usize,
    pub file: String,
    pub working_changed: bool,
    pub open: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetBranches {
    pub set_id: String,
    pub file: String,
    pub branches: Vec<BranchRow>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchListResult {
    pub sets: Vec<SetBranches>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchCreatedResult {
    pub action: &'static str,
    pub set_id: String,
    pub branch: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchDeletedResult {
    pub action: &'static str,
    pub set_id: String,
    pub branch: String,
    pub file: String,
    pub file_removed: bool,
    pub hub_synced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchRenamedResult {
    pub action: &'static str,
    pub set_id: String,
    pub old_name: String,
    pub new_name: String,
    pub old_file: String,
    pub new_file: String,
    pub hub_synced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_error: Option<String>,
}

/// Lists active branches for every set in the repo, or for `set` alone when named.
pub fn list(cx: &Context, cwd: &Path, set: Option<&str>) -> Result<BranchListResult, CliError> {
    let repo = open(cx, cwd)?;
    let all_sets = repo.sets()?;
    let target_sets: Vec<(String, String)> = match set {
        Some(name) => {
            let file = resolve(&working_files(&repo)?, name)?;
            let main_rel = all_sets
                .get(&file.set_id)
                .cloned()
                .unwrap_or_else(|| file.file.clone());
            vec![(file.set_id, main_rel)]
        }
        None => {
            let mut entries: Vec<(String, String)> = all_sets.into_iter().collect();
            entries.sort_by(|a, b| a.1.cmp(&b.1));
            entries
        }
    };

    let mut sets = Vec::with_capacity(target_sets.len());
    for (set_id, main_rel) in target_sets {
        let branches = repo
            .list_branches(&set_id)?
            .into_iter()
            .map(|info| {
                let open = cx.is_file_open(repo.daw(), &info.file);
                BranchRow {
                    name: info.name,
                    head: info.head.map(|id| id.to_string()),
                    save_count: info.save_count,
                    file: rel_path(repo.root(), &info.file),
                    working_changed: info.working_changed,
                    open,
                }
            })
            .collect();
        sets.push(SetBranches {
            set_id,
            file: main_rel,
            branches,
        });
    }
    Ok(BranchListResult { sets })
}

/// Creates a new branch `name` from `from_commit` (or from `main`'s head / latest save).
pub fn create(
    cx: &mut Context,
    cwd: &Path,
    name: &str,
    set: Option<&str>,
    from_commit: Option<&str>,
) -> Result<BranchCreatedResult, CliError> {
    let repo = open(cx, cwd)?;
    let (set_id, from_id) = match from_commit {
        Some(prefix) => {
            let (id, _) = resolve_prefix(&repo, prefix, Scope::Commits)?;
            let commit_set_id = repo.read_commit(&id)?.set_id;
            if let Some(set_name) = set {
                let resolved = resolve(&working_files(&repo)?, set_name)?;
                if resolved.set_id != commit_set_id {
                    return Err(CliError(format!(
                        "Commit `{prefix}` does not belong to set `{set_name}`."
                    )));
                }
            }
            (commit_set_id, Some(id))
        }
        None => (target(cx, &repo, set, false)?.set_id, None),
    };

    let path = repo.create_branch(&set_id, name, from_id.as_ref())?;
    let head = repo.read_ref(&set_id, name)?.map(|id| id.to_string());
    Ok(BranchCreatedResult {
        action: "created",
        set_id,
        branch: name.to_string(),
        file: rel_path(repo.root(), &path),
        head,
    })
}

/// Deletes branch `name` locally (refusing `main` and open files) and syncs the soft-delete
/// to the hub when the repo is bound.
pub fn delete(
    cx: &mut Context,
    cwd: &Path,
    name: &str,
    set: Option<&str>,
    keep_file: bool,
) -> Result<BranchDeletedResult, CliError> {
    let repo = open(cx, cwd)?;
    let (set_id, branch_name) = resolve_branch_for_mutation(cx, &repo, set, name)?;

    let deleted = repo.delete_branch(&set_id, &branch_name, !keep_file, |path| {
        cx.is_file_open(repo.daw(), path)
    })?;

    let (hub_synced, hub_error) = sync_remote_mutation(
        cx,
        &repo,
        PendingHubOp::DeleteBranch {
            set_id: deleted.set_id.clone(),
            branch: deleted.branch.clone(),
        },
        |backend| backend.delete_branch(&deleted.set_id, &deleted.branch),
    );

    Ok(BranchDeletedResult {
        action: "deleted",
        set_id: deleted.set_id,
        branch: deleted.branch,
        file: rel_path(repo.root(), &deleted.file),
        file_removed: deleted.file_removed,
        hub_synced,
        hub_error,
    })
}

/// Renames branch `old_name` to `new_name` locally (refusing `main`, collisions and open files)
/// and syncs the rename to the hub when the repo is bound.
pub fn rename(
    cx: &mut Context,
    cwd: &Path,
    old_name: &str,
    new_name: &str,
    set: Option<&str>,
) -> Result<BranchRenamedResult, CliError> {
    let repo = open(cx, cwd)?;
    let (set_id, stored_old) = resolve_branch_for_mutation(cx, &repo, set, old_name)?;

    let renamed = repo.rename_branch(&set_id, &stored_old, new_name, |path| {
        cx.is_file_open(repo.daw(), path)
    })?;

    let (hub_synced, hub_error) = sync_remote_mutation(
        cx,
        &repo,
        PendingHubOp::RenameBranch {
            set_id: renamed.set_id.clone(),
            old_name: renamed.old_name.clone(),
            new_name: renamed.new_name.clone(),
        },
        |backend| backend.rename_branch(&renamed.set_id, &renamed.old_name, &renamed.new_name),
    );

    Ok(BranchRenamedResult {
        action: "renamed",
        set_id: renamed.set_id,
        old_name: renamed.old_name,
        new_name: renamed.new_name,
        old_file: rel_path(repo.root(), &renamed.old_file),
        new_file: rel_path(repo.root(), &renamed.new_file),
        hub_synced,
        hub_error,
    })
}

fn resolve_branch_for_mutation(
    cx: &mut Context,
    repo: &Repo,
    set: Option<&str>,
    branch: &str,
) -> Result<(String, String), CliError> {
    if branch.eq_ignore_ascii_case("main") {
        return Err(RepoError::MainBranchProtected.into());
    }
    resolve_set_and_branch(cx, repo, set, branch)
}

/// Runs a remote branch mutation when `repo` is bound (HTTP hub or folder remote).
/// A 404 (branch never pushed) is treated as cleanly unneeded (`(false, None)`); any other failure
/// queues `pending_op` in local repo state so the next `dit push` replays it without permanent desync.
fn sync_remote_mutation(
    cx: &mut Context,
    repo: &Repo,
    pending_op: PendingHubOp,
    op: impl FnOnce(&dyn RemoteBackend) -> Result<(), RemoteError>,
) -> (bool, Option<String>) {
    let target = match repo.remote_target() {
        Ok(Some(target)) => target,
        Ok(None) => return (false, None),
        Err(error) => {
            let msg = error.to_string();
            cx.say(format_args!(
                "warning: could not read remote binding: {msg}"
            ));
            return (false, Some(msg));
        }
    };
    let binding = target.binding_key();
    match target {
        RemoteTarget::Folder(path) => match crate::remote::open_folder_remote(cx, &path) {
            Ok(folder) => match op(&folder) {
                Ok(()) => (true, None),
                Err(RemoteError::Refused { status: 404, .. }) => (false, None),
                Err(error) => {
                    let _ = repo.queue_pending_hub_op(&binding, pending_op);
                    let msg = error.to_string();
                    cx.say(format_args!(
                        "warning: updated locally, but could not sync to remote (queued for next dit push): {msg}"
                    ));
                    (false, Some(msg))
                }
            },
            Err(error) => {
                let _ = repo.queue_pending_hub_op(&binding, pending_op);
                let msg = error.to_string();
                cx.say(format_args!(
                    "warning: updated locally, but could not sync to remote (queued for next dit push): {msg}"
                ));
                (false, Some(msg))
            }
        },
        RemoteTarget::Hub(hub_binding) => {
            let remote = match cx.remote.open() {
                Ok(remote) => remote,
                Err(error) => {
                    let _ = repo.queue_pending_hub_op(&binding, pending_op);
                    let msg = error.to_string();
                    cx.say(format_args!(
                        "warning: updated locally, but could not sync to hub (queued for next dit push): {msg}"
                    ));
                    return (false, Some(msg));
                }
            };
            if let Ok(bound) = Instance::parse(&hub_binding.instance)
                && bound != *remote.client().instance()
            {
                let _ = repo.queue_pending_hub_op(&binding, pending_op);
                let msg = format!(
                    "This repo pushes to {}; dit is signed in to {}.",
                    bound.url(),
                    remote.client().instance().url()
                );
                cx.say(format_args!(
                    "warning: updated locally, but could not sync to hub (queued for next dit push): {msg}"
                ));
                return (false, Some(msg));
            }
            let http = remote::HttpRemote::new(&remote, hub_binding.repo);
            match op(&http) {
                Ok(()) => (true, None),
                Err(RemoteError::Refused { status: 404, .. }) => (false, None),
                Err(error) => {
                    let _ = repo.queue_pending_hub_op(&binding, pending_op);
                    let msg = error.to_string();
                    cx.say(format_args!(
                        "warning: updated locally, but could not sync to hub (queued for next dit push): {msg}"
                    ));
                    (false, Some(msg))
                }
            }
        }
    }
}
