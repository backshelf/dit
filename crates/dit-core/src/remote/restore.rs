//! Restoring a commit the hub holds as a new branch of a repo on this computer,
//! or cloning the hub repo into a chosen folder first (`restore_into`) when the
//! repo is not tracked locally yet.

use std::path::{Path, PathBuf};

use serde::Serialize;
use thiserror::Error;

use super::backend::{CommitSelector, Remote as RemoteBackend, RemoteCommitInfo};
use super::fetch_objects::{FetchError, ObjectFetcher, write_objects_to_store};
use super::http::HttpRemote;
use super::sync::{self, SyncError, SyncProgress};
use super::{Remote, RemoteError};
use crate::daw::{Daw, Registry};
use crate::repo::{MAIN_BRANCH, Repo, RepoError};
use crate::store::{
    ObjectId, ObjectKind, ObjectRead, Store, StoreError, decode_chunked, read_tree_object,
};

/// Where a restore is, for a progress bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Objects fetched so far; said after each fetch the hub answers.
    Fetching { objects: usize },
    /// The objects are being stored and the file written.
    Writing,
}

/// What a restore made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Restored {
    /// The repo's project folder.
    pub repo: PathBuf,
    pub set_id: String,
    pub branch: String,
    /// The new working file.
    pub file: PathBuf,
    /// The commit the branch starts from.
    pub commit: ObjectId,
    /// Objects fetched from the hub; none for a commit this repo already held.
    pub fetched: usize,
    /// Requests that fetched them.
    pub requests: usize,
}

/// Why a restore did not happen. Each message is one line the cli prints.
#[derive(Debug, Error)]
pub enum RestoreError {
    #[error("Not tracked by dit on this computer.")]
    NotTracked,
    #[error("That commit has no save to restore.")]
    NoSave,
    #[error(
        "The hub does not hold all of that commit's history ({} objects missing), so it cannot be restored.",
        .0.len()
    )]
    Incomplete(Vec<ObjectId>),
    #[error(
        "That commit is on branch {0}, which this computer does not have, so a branch made from it could not be pushed."
    )]
    BranchNotHere(String),
    #[error("{} already exists. Try the name {suggestion}.", .path.display())]
    BranchFileExists { path: PathBuf, suggestion: String },
    #[error("A branch named {name} already exists. Try the name {suggestion}.")]
    BranchExists { name: String, suggestion: String },
    #[error("Destination {} already exists and is not empty.", .0.display())]
    DestinationExists(PathBuf),
    #[error("The hub's answer is not what was asked for: {0}")]
    BadAnswer(String),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<FetchError> for RestoreError {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::Incomplete(hashes) => RestoreError::Incomplete(hashes),
            FetchError::BadAnswer(detail) => RestoreError::BadAnswer(detail),
            FetchError::Remote(error) => RestoreError::Remote(error),
            FetchError::Store(error) => RestoreError::Store(error),
        }
    }
}

impl From<SyncError> for RestoreError {
    fn from(error: SyncError) -> Self {
        match error {
            SyncError::DestinationExists(path) => RestoreError::DestinationExists(path),
            SyncError::Incomplete(hashes) => RestoreError::Incomplete(hashes),
            SyncError::BadAnswer(detail) => RestoreError::BadAnswer(detail),
            SyncError::Remote(error) => RestoreError::Remote(error),
            SyncError::Repo(error) => RestoreError::Repo(error),
            SyncError::Store(error) => RestoreError::Store(error),
            SyncError::NotBound | SyncError::OtherInstance { .. } | SyncError::NoSuchSet(_) => {
                RestoreError::BadAnswer(error.to_string())
            }
        }
    }
}

/// Restores the commit selected by `selector` from any [`RemoteBackend`] as a new branch `name`
/// of the local repo, among `repos`, that matches `remote` and holds the commit's set.
pub fn restore_from(
    repos: &[PathBuf],
    registry: &Registry,
    remote: &dyn RemoteBackend,
    selector: &CommitSelector,
    name: Option<&str>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Restored, RestoreError> {
    let view = remote.lookup_commit(selector)?;
    let repo = locate(repos, registry, remote, &view.set_id)?;
    restore_into_open_repo(&repo, remote, &view, name, 0, 0, progress)
}

/// Restores the commit selected by `selector` from any [`RemoteBackend`] when its repo is not yet
/// tracked on this computer: clones the remote into `destination` and checks out the restore branch.
pub fn restore_from_into(
    destination: &Path,
    daw: &'static dyn Daw,
    remote: &dyn RemoteBackend,
    selector: &CommitSelector,
    name: Option<&str>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Restored, RestoreError> {
    let view = remote.lookup_commit(selector)?;

    let cloned = sync::clone_from(remote, destination, daw, &mut |step| match step {
        SyncProgress::Fetching { objects } => progress(Progress::Fetching { objects }),
        SyncProgress::Writing => progress(Progress::Writing),
    })?;

    let registry = Registry::new(vec![daw])
        .map_err(|error| RestoreError::BadAnswer(format!("daw registry: {error}")))?;
    let repo = Repo::open(&cloned.path, &registry)?;
    restore_into_open_repo(
        &repo,
        remote,
        &view,
        name,
        cloned.objects_fetched,
        cloned.requests,
        progress,
    )
}

/// Restores the hub's commit `commit_id` as a new branch `name` of the repo, among `repos`, that is bound to the
/// commit's hub repo and has its set. `name` is the branch to make; without one it is `restore-` and the commit's
/// first seven hex digits, made unique. `progress` hears each step.
pub fn restore(
    repos: &[PathBuf],
    registry: &Registry,
    remote: &Remote,
    commit_id: i64,
    name: Option<&str>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Restored, RestoreError> {
    let http = HttpRemote::for_commit_lookup(remote);
    restore_from(
        repos,
        registry,
        &http,
        &CommitSelector::HubId(commit_id),
        name,
        progress,
    )
}

/// Restores `commit_id` when its hub repo is not yet tracked on this computer:
/// clones the repo into `destination`, binds it to the hub, and checks out the
/// restore branch cleanly.
pub fn restore_into(
    destination: &Path,
    daw: &'static dyn Daw,
    remote: &Remote,
    commit_id: i64,
    name: Option<&str>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Restored, RestoreError> {
    let http = HttpRemote::for_commit_lookup(remote);
    restore_from_into(
        destination,
        daw,
        &http,
        &CommitSelector::HubId(commit_id),
        name,
        progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn restore_into_open_repo(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    view: &RemoteCommitInfo,
    name: Option<&str>,
    prior_fetched: usize,
    prior_requests: usize,
    progress: &mut dyn FnMut(Progress),
) -> Result<Restored, RestoreError> {
    repo.check_no_operation_in_progress()?;
    let hash = view.hash;
    let hash_hex = hash.to_string();
    let set_id = view.set_id.as_str();
    let branch = resolve_branch_name(repo, set_id, &hash_hex, name)?;

    let mut extra_fetched = 0;
    let mut extra_requests = 0;

    if !commit_is_materialisable(repo, &hash) {
        let save_hash = view.save_hash.ok_or(RestoreError::NoSave)?;
        if !repo.store().contains(&hash)
            && view.branch != MAIN_BRANCH
            && !repo.branch_files(set_id)?.contains_key(&view.branch)
        {
            return Err(RestoreError::BranchNotHere(view.branch.clone()));
        }

        let mut on_progress = |objects| {
            progress(Progress::Fetching {
                objects: prior_fetched + objects,
            });
        };
        let mut fetcher = ObjectFetcher::new(remote, Some(repo.store()), &mut on_progress);
        fetcher.fetch_chains_and_saves(
            set_id,
            view.session_id,
            &[hash],
            &[save_hash],
            &[save_hash],
        )?;
        let fetched_commit = fetcher.read_commit(&hash)?;
        if fetched_commit.save != save_hash {
            return Err(RestoreError::BadAnswer(
                "a commit that does not name the save the remote says it does".to_string(),
            ));
        }

        extra_fetched = fetcher.objects.len();
        extra_requests = fetcher.requests;
        let fetched_objects = fetcher.into_objects();
        progress(Progress::Writing);
        write_objects_to_store(&fetched_objects, repo.store())?;
    } else {
        progress(Progress::Writing);
    }

    let file = repo
        .checkout_new_branch(&hash, &branch)
        .map_err(|error| match error {
            RepoError::BranchFileExists(path) => RestoreError::BranchFileExists {
                suggestion: suggestion(repo, set_id, &branch),
                path,
            },
            RepoError::BranchExists(existing) => RestoreError::BranchExists {
                suggestion: suggestion(repo, set_id, &branch),
                name: existing,
            },
            other => other.into(),
        })?;
    repo.record_save(&file)?;
    Ok(Restored {
        repo: repo.root().to_path_buf(),
        set_id: set_id.to_string(),
        branch,
        file,
        commit: hash,
        fetched: prior_fetched + extra_fetched,
        requests: prior_requests + extra_requests,
    })
}

/// Returns `true` when `repo` already holds the commit, its save, and every
/// tree/side/leaf/chunk object required to materialise the commit's working file.
fn commit_is_materialisable(repo: &Repo, commit_id: &ObjectId) -> bool {
    let store = repo.store();
    let Ok(commit) = repo.read_commit(commit_id) else {
        return false;
    };
    let Ok(save) = repo.read_save(&commit.save) else {
        return false;
    };
    if let Some(raw) = &save.raw {
        return leaf_is_complete(store, raw);
    }
    let Some((tree, side)) = save.document() else {
        return false;
    };
    if !store.contains(side) {
        return false;
    }
    let Ok(tree_obj) = read_tree_object(store, tree) else {
        return false;
    };
    tree_obj
        .parts
        .iter()
        .flat_map(|part| &part.leaves)
        .all(|leaf| leaf_is_complete(store, &leaf.object))
}

fn leaf_is_complete(store: &Store, leaf_id: &ObjectId) -> bool {
    match store.get(leaf_id) {
        Ok((ObjectKind::Blob, _)) => true,
        Ok((ObjectKind::Chunked, body)) => decode_chunked(&body)
            .map(|chunks| chunks.iter().all(|c| store.contains(c)))
            .unwrap_or(false),
        _ => false,
    }
}

fn resolve_branch_name(
    repo: &Repo,
    set_id: &str,
    commit_hash_hex: &str,
    name: Option<&str>,
) -> Result<String, RestoreError> {
    match name {
        Some(name) => {
            crate::repo::check_branch_name(name)?;
            if name.eq_ignore_ascii_case(MAIN_BRANCH) {
                return Err(RepoError::BadBranchName(name.to_string()).into());
            }
            let folded = name.to_lowercase();
            let branches = repo.branch_files(set_id)?;
            if let Some(existing) = branches.keys().find(|key| key.to_lowercase() == folded) {
                return Err(RestoreError::BranchExists {
                    suggestion: suggestion(repo, set_id, name),
                    name: existing.clone(),
                });
            }
            let sets = repo.sets()?;
            if let Some(main_rel) = sets.get(set_id) {
                let target = repo
                    .root()
                    .join(crate::repo::branch_file_name(main_rel, name));
                if target.exists() {
                    return Err(RestoreError::BranchFileExists {
                        suggestion: suggestion(repo, set_id, name),
                        path: target,
                    });
                }
            }
            Ok(name.to_string())
        }
        None => Ok(repo.free_branch_name(set_id, &format!("restore-{}", &commit_hash_hex[..7]))?),
    }
}

/// A branch name like `name` that is free, for an error to offer.
fn suggestion(repo: &Repo, set_id: &str, name: &str) -> String {
    repo.free_branch_name(set_id, name)
        .unwrap_or_else(|_| format!("{name}-2"))
}

/// The first of `repos` that is bound to `remote` and has `set_id`.
fn locate(
    repos: &[PathBuf],
    registry: &Registry,
    remote: &dyn RemoteBackend,
    set_id: &str,
) -> Result<Repo, RestoreError> {
    for path in repos {
        let Ok(repo) = Repo::open(path, registry) else {
            continue;
        };
        if remote.matches_repo(&repo) && repo.sets().is_ok_and(|sets| sets.contains_key(set_id)) {
            return Ok(repo);
        }
    }
    Err(RestoreError::NotTracked)
}

#[cfg(test)]
mod shapes {
    use super::super::hub::HubCommitRecord;

    /// `GET /commits/:id`, as the hub answered it (extra fields kept).
    #[test]
    fn the_hubs_commit_body_parses() {
        let view: HubCommitRecord = serde_json::from_str(
            r#"{"id":3,"hash":"6a5798d5591ff85f31d07689492014ad755c0bfd9508bbabdb9669d0717cff1e","parentHash":"0aa2e1b2159480990873d9c55c4a3792d3ef350dbd532a8132efd8715fd7c0b3","saveHash":"eede44dfc5ac8f98c05e7bcba5cefb101345cb97ebe566fe96dfc9185cf342cb","message":"faster still","kind":"user","committedAt":"2026-10-21T06:13:09.604Z","branch":"main","ditSetId":"5b021f3004dcfce3","repoId":1,"repoName":"Arranged Project","projectId":42,"sessionId":1,"sessionName":"Arranged Set"}"#,
        )
        .unwrap();
        assert_eq!(
            (
                view.repo_id,
                view.repo_name.as_str(),
                view.project_id,
                view.session_id,
                view.branch.as_str()
            ),
            (1, "Arranged Project", 42, 1, "main")
        );
        assert!(view.save_hash.is_some());
    }
}
