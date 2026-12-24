//! Cloning a hub repo onto this computer, fetching remote tracking refs, and
//! pulling updates safely without ever overwriting local work.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::backend::{Remote as RemoteBackend, RemoteRepoInfo, RemoteSetInfo};
use super::fetch_objects::{FetchError, ObjectFetcher, write_objects_to_store};
use super::http::HttpRemote;
use super::{Instance, Remote, RemoteError};
use crate::daw::Daw;
use crate::meta::SampleKind;
use crate::repo::{
    MAIN_BRANCH, PushedBranch, PushedSet, RemoteBinding, Repo, RepoError, SampleContainment, Save,
    branch_file_name, check_branch_name, check_sample_containment, check_set_id, write_new_file,
    write_new_file_with,
};
use crate::store::{ObjectId, StoreError};

/// Progress updates emitted during `clone`, `fetch` and `pull`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncProgress {
    /// Objects fetched so far from the hub.
    Fetching { objects: usize },
    /// Writing objects and materialising set files on disk.
    Writing,
}

/// Errors returned by `clone`, `fetch` and `pull`.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error(
        "This repo is not bound to a remote. Run dit remote add <path> or bind it with a hub integration first."
    )]
    NotBound,
    #[error("This repo pushes to {bound}; dit is signed in to {signed_in}. Run dit login {bound}.")]
    OtherInstance { bound: String, signed_in: String },
    #[error("This repo has no set {0}.")]
    NoSuchSet(String),
    #[error("Destination {} already exists and is not empty.", .0.display())]
    DestinationExists(PathBuf),
    #[error(
        "The hub does not hold all required objects ({} missing).",
        .0.len()
    )]
    Incomplete(Vec<ObjectId>),
    #[error("The hub's answer is not what was asked for: {0}")]
    BadAnswer(String),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<FetchError> for SyncError {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::Incomplete(hashes) => SyncError::Incomplete(hashes),
            FetchError::BadAnswer(msg) => SyncError::BadAnswer(msg),
            FetchError::Remote(e) => SyncError::Remote(e),
            FetchError::Store(e) => SyncError::Store(e),
        }
    }
}

/// One branch materialised during [`clone`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClonedBranch {
    pub name: String,
    pub file: PathBuf,
    pub commit: Option<ObjectId>,
}

/// One set materialised during [`clone`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClonedSet {
    pub set_id: String,
    pub session_id: i64,
    pub relative_path: String,
    pub branches: Vec<ClonedBranch>,
}

/// Summary returned by [`clone`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloneReport {
    pub path: PathBuf,
    pub repo_id: i64,
    pub repo_name: String,
    pub sets: Vec<ClonedSet>,
    pub skipped_sets: Vec<String>,
    pub samples_materialized: usize,
    pub objects_fetched: usize,
    pub requests: usize,
}

/// One remote tracking ref updated during [`fetch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatedRef {
    pub set_id: String,
    pub branch: String,
    pub old_commit: Option<ObjectId>,
    pub new_commit: ObjectId,
}

/// Summary returned by [`fetch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchReport {
    pub repo_id: i64,
    pub sets_checked: usize,
    pub updated_refs: Vec<UpdatedRef>,
    pub objects_fetched: usize,
    pub requests: usize,
}

/// Options controlling [`pull`].
#[derive(Debug, Clone, Default)]
pub struct PullOptions {
    /// Pull only this set id; all sets when `None`.
    pub set: Option<String>,
    /// Pull only this branch; all branches when `None`.
    pub branch: Option<String>,
    /// Optional `YYYY-MM-DD` suffix override for `@hub-<date>` sibling files;
    /// defaults to today's UTC date.
    pub date_override: Option<String>,
}

/// Why [`pull`] wrote a `@hub-<date>` sibling file instead of overwriting the
/// working file in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SiblingReason {
    /// Local branch has uncommitted or unpushed edits on disk or in the log.
    LocalEdits,
    /// Local and remote commits diverged (neither is an ancestor of the other).
    Diverged,
    /// The working file is currently open in the DAW.
    OpenInDaw,
    /// An untracked file already exists at the destination path.
    FileExists,
}

/// Per-branch outcome of [`pull`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum PullOutcome {
    /// Already at the hub's commit.
    UpToDate {
        set_id: String,
        branch: String,
        commit: ObjectId,
    },
    /// Local branch is strictly ahead of the hub (unpushed local commits).
    Ahead {
        set_id: String,
        branch: String,
        local: ObjectId,
        remote: ObjectId,
    },
    /// New set or branch materialised on disk for the first time.
    Created {
        set_id: String,
        branch: String,
        file: PathBuf,
        commit: ObjectId,
    },
    /// Clean local branch fast-forwarded and materialised in place.
    FastForwarded {
        set_id: String,
        branch: String,
        file: PathBuf,
        from: Option<ObjectId>,
        to: ObjectId,
    },
    /// Working file was preserved untouched and the hub version was written to
    /// a sibling `<stem> @hub-<YYYY-MM-DD>.<ext>` file.
    SiblingWritten {
        set_id: String,
        branch: String,
        file: PathBuf,
        sibling: PathBuf,
        reason: SiblingReason,
        local: Option<ObjectId>,
        remote: ObjectId,
    },
}

/// Summary returned by [`pull`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullReport {
    pub fetch: FetchReport,
    pub outcomes: Vec<PullOutcome>,
    pub samples_materialized: usize,
}

/// Computes the default clone destination folder `<Name> Project` under
/// `parent`, sanitising path separators and avoiding a doubled `Project` suffix.
pub fn default_clone_dir(parent: &Path, repo_name: &str) -> PathBuf {
    let mut clean: String = repo_name
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();
    clean = clean.trim_matches(['.', ' ']).to_string();
    if clean.is_empty() {
        clean = "Project".to_string();
    }
    let folder = if clean.to_lowercase().ends_with(" project") {
        clean
    } else {
        format!("{clean} Project")
    };
    parent.join(folder)
}

/// Clones any [`RemoteBackend`] into `destination`, creating `.dit/`, binding `[remote]`,
/// fetching all sets, branches, commits, objects and available pushed samples, and materialising
/// every set at its branch tips.
///
/// Refuses to write into a non-empty existing `destination` and skips sets whose relative paths
/// sit inside DAW-managed subfolders (`Backup/`, `Freeze/`, `Recorded/`).
pub fn clone_from(
    remote: &dyn RemoteBackend,
    destination: &Path,
    daw: &'static dyn Daw,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<CloneReport, SyncError> {
    ensure_empty_destination(destination)?;

    let remote_repo = remote.inspect()?;
    let default_ext = daw.set_extensions().first().copied().unwrap_or("als");

    struct PlannedBranch {
        name: String,
        head: Option<ObjectId>,
        tip_save: Option<ObjectId>,
    }
    struct PlannedSet<'a> {
        set: &'a RemoteSetInfo,
        main_rel: String,
        branches: Vec<PlannedBranch>,
    }

    let mut planned = Vec::new();
    let mut skipped_sets = Vec::new();

    for set in &remote_repo.sets {
        if check_set_id(&set.set_id).is_err() {
            skipped_sets.push(set.set_id.clone());
            continue;
        }
        let main_rel = set.effective_relative_path(default_ext);
        if !is_safe_set_rel(&main_rel, daw) {
            skipped_sets.push(main_rel);
            continue;
        }
        let mut seen_folded = HashSet::new();
        let mut branches = Vec::new();
        // Order `main` first, then other active branches alphabetically.
        let mut ordered: Vec<_> = set.branches.iter().collect();
        ordered.sort_by(|a, b| {
            let a_main = a.name != MAIN_BRANCH;
            let b_main = b.name != MAIN_BRANCH;
            (a_main, &a.name).cmp(&(b_main, &b.name))
        });
        for branch in ordered {
            if check_branch_name(&branch.name).is_err() {
                continue;
            }
            if !seen_folded.insert(branch.name.to_lowercase()) {
                continue;
            }
            branches.push(PlannedBranch {
                name: branch.name.clone(),
                head: branch.head_commit,
                tip_save: branch.head_save,
            });
        }
        planned.push(PlannedSet {
            set,
            main_rel,
            branches,
        });
    }

    let mut fetch_cb = |count| progress(SyncProgress::Fetching { objects: count });
    let mut fetcher = ObjectFetcher::new(remote, None, &mut fetch_cb);

    let mut tip_save_ids = Vec::new();
    for plan in &planned {
        let tip_commits: Vec<ObjectId> = plan.branches.iter().filter_map(|b| b.head).collect();
        let tip_saves: Vec<ObjectId> = plan.branches.iter().filter_map(|b| b.tip_save).collect();
        fetcher.fetch_chains_and_saves(
            &plan.set.set_id,
            plan.set.session_id,
            &tip_commits,
            &[],
            &tip_saves,
        )?;
        for branch in &plan.branches {
            let save_id = match (branch.tip_save, branch.head) {
                (Some(s), _) => Some(s),
                (None, Some(c)) => Some(fetcher.read_commit(&c)?.save),
                (None, None) => None,
            };
            if let Some(save_id) = save_id {
                if !tip_saves.contains(&save_id) {
                    fetcher.fetch_chains_and_saves(
                        &plan.set.set_id,
                        plan.set.session_id,
                        &[],
                        &[],
                        &[save_id],
                    )?;
                }
                tip_save_ids.push(save_id);
            }
        }
    }

    // Best-effort fetch of pushed samples referenced by tip saves.
    let mut sample_refs = Vec::new();
    for save_id in &tip_save_ids {
        let save = fetcher.read_save(save_id)?;
        for sample in save.samples {
            if sample.kind == SampleKind::Project
                && let (Some(rel), Some(obj)) = (sample.relative, sample.object)
            {
                sample_refs.push((rel, obj));
            }
        }
    }
    let sample_ids: Vec<ObjectId> = sample_refs.iter().map(|(_, id)| *id).collect();
    let available_samples = fetcher.fetch_sample_leaves(&sample_ids)?;

    let objects_fetched = fetcher.objects.len();
    let requests = fetcher.requests;
    let fetched_objects = fetcher.into_objects();

    progress(SyncProgress::Writing);
    ensure_empty_destination(destination)?;
    let repo = Repo::init_for_clone(destination, daw)?;
    remote.bind_cloned_repo(&repo)?;
    let binding = remote.binding_key();
    repo.cache_push_samples(remote_repo.push_samples)?;
    write_objects_to_store(&fetched_objects, repo.store())?;

    let mut cloned_sets = Vec::new();
    for plan in planned {
        let mut pushed_branches = BTreeMap::new();
        let mut cloned_branches = Vec::new();
        for branch in plan.branches {
            let tip_save_id = match (branch.tip_save, branch.head) {
                (Some(s), _) => Some(s),
                (None, Some(c)) => Some(repo.read_commit(&c)?.save),
                (None, None) => None,
            };
            let rel = if branch.name == MAIN_BRANCH {
                plan.main_rel.clone()
            } else {
                branch_file_name(&plan.main_rel, &branch.name)
            };
            let file_path = repo.root().join(&rel);

            let log_saves = match (branch.head, tip_save_id) {
                (Some(head), _) => collect_branch_saves(&repo, &head, &branch.name)?,
                (None, Some(save)) => vec![save],
                (None, None) => Vec::new(),
            };

            if let Some(save_id) = tip_save_id {
                let save = repo.read_save(&save_id)?;
                let bytes = repo.materialise(&save)?;
                write_new_file(&file_path, &bytes)?;
            }

            let branch_rel = (branch.name != MAIN_BRANCH).then_some(rel.as_str());
            repo.record_synced_branch(
                &plan.set.set_id,
                &plan.main_rel,
                &branch.name,
                branch_rel,
                branch.head.as_ref(),
                branch.head.as_ref(),
                &log_saves,
            )?;

            let samples_synced = remote_repo.push_samples.pushing()
                && tip_save_samples_available(&repo, tip_save_id, &available_samples)?;
            pushed_branches.insert(
                branch.name.clone(),
                PushedBranch {
                    commit: branch.head,
                    saves: log_saves,
                    samples: if samples_synced { branch.head } else { None },
                    lineage: branch.head,
                    segments_through: None,
                },
            );
            cloned_branches.push(ClonedBranch {
                name: branch.name,
                file: file_path,
                commit: branch.head,
            });
        }

        repo.write_pushed(
            &plan.set.set_id,
            &PushedSet {
                instance: binding.instance.clone(),
                repo_id: binding.repo,
                session_id: plan.set.session_id,
                branches: pushed_branches,
            },
        )?;

        cloned_sets.push(ClonedSet {
            set_id: plan.set.set_id.clone(),
            session_id: plan.set.session_id,
            relative_path: plan.main_rel,
            branches: cloned_branches,
        });
    }

    let samples_materialized = materialize_samples(&repo, &sample_refs, &available_samples)?;

    Ok(CloneReport {
        path: repo.root().to_path_buf(),
        repo_id: remote_repo.repo_id,
        repo_name: remote_repo.name,
        sets: cloned_sets,
        skipped_sets,
        samples_materialized,
        objects_fetched,
        requests,
    })
}

/// Clones hub repo `repo_id` into `destination`, creating `.dit/`, binding
/// `[remote]`, fetching all sets, branches, commits, objects and available
/// pushed samples, and materialising every set at its branch tips.
///
/// Refuses to write into a non-empty existing `destination` and skips sets
/// whose relative paths sit inside DAW-managed subfolders (`Backup/`,
/// `Freeze/`, `Recorded/`).
pub fn clone(
    remote: &Remote,
    repo_id: i64,
    destination: &Path,
    daw: &'static dyn Daw,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<CloneReport, SyncError> {
    let http = HttpRemote::new(remote, repo_id);
    clone_from(&http, destination, daw, progress)
}

/// Fetches remote refs (`.dit/refs/remotes/<set_id>/<branch>`) and missing
/// commit, save, tree and leaf objects from any [`RemoteBackend`] without touching
/// working set files or local branch refs.
pub fn fetch_from(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    set_filter: Option<&str>,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<FetchReport, SyncError> {
    let (report, _) = fetch_from_inner(repo, remote, set_filter, progress)?;
    Ok(report)
}

/// Fetches remote refs (`.dit/refs/remotes/<set_id>/<branch>`) and missing
/// commit, save, tree and leaf objects from the hub without touching any
/// working `.als` files or local branch refs.
pub fn fetch(
    repo: &Repo,
    remote: &Remote,
    set_filter: Option<&str>,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<FetchReport, SyncError> {
    let binding = repo.remote_binding()?.ok_or(SyncError::NotBound)?;
    verify_bound_instance(remote, &binding)?;
    let http = HttpRemote::new(remote, binding.repo);
    fetch_from(repo, &http, set_filter, progress)
}

fn fetch_from_inner(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    set_filter: Option<&str>,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<(FetchReport, RemoteRepoInfo), SyncError> {
    let remote_repo = remote.inspect()?;
    repo.cache_push_samples(remote_repo.push_samples)?;

    if let Some(target_set) = set_filter {
        let local_has = repo.sets()?.contains_key(target_set);
        let remote_has = remote_repo.sets.iter().any(|s| s.set_id == target_set);
        if !local_has && !remote_has {
            return Err(SyncError::NoSuchSet(target_set.to_string()));
        }
    }

    let mut fetch_cb = |count| progress(SyncProgress::Fetching { objects: count });
    let mut fetcher = ObjectFetcher::new(remote, Some(repo.store()), &mut fetch_cb);

    let mut sets_checked = 0;
    let mut pending_refs: Vec<(String, String, ObjectId)> = Vec::new();

    for set in &remote_repo.sets {
        if let Some(filter) = set_filter
            && set.set_id != filter
        {
            continue;
        }
        if check_set_id(&set.set_id).is_err() {
            continue;
        }
        sets_checked += 1;

        let mut tip_commits = Vec::new();
        let mut tip_saves = Vec::new();
        for branch in &set.branches {
            if check_branch_name(&branch.name).is_err() {
                continue;
            }
            if let Some(head) = branch.head_commit {
                pending_refs.push((set.set_id.clone(), branch.name.clone(), head));
                tip_commits.push(head);
            }
            if let Some(save) = branch.head_save {
                tip_saves.push(save);
            }
        }
        if !tip_commits.is_empty() || !tip_saves.is_empty() {
            fetcher.fetch_chains_and_saves(
                &set.set_id,
                set.session_id,
                &tip_commits,
                &[],
                &tip_saves,
            )?;
            // Ensure tip commits whose save hash was omitted still have their save contents fetched.
            let mut extra_materialise = Vec::new();
            for head in &tip_commits {
                let save_id = fetcher.read_commit(head)?.save;
                if !tip_saves.contains(&save_id) {
                    extra_materialise.push(save_id);
                }
            }
            if !extra_materialise.is_empty() {
                fetcher.fetch_chains_and_saves(
                    &set.set_id,
                    set.session_id,
                    &[],
                    &[],
                    &extra_materialise,
                )?;
            }
        }
    }

    let objects_fetched = fetcher.objects.len();
    let requests = fetcher.requests;
    let fetched_objects = fetcher.into_objects();
    if objects_fetched > 0 {
        progress(SyncProgress::Writing);
        write_objects_to_store(&fetched_objects, repo.store())?;
    }

    let mut updated_refs = Vec::new();
    for (set_id, branch, new_commit) in pending_refs {
        let old_commit = repo.read_remote_ref(&set_id, &branch)?;
        if old_commit != Some(new_commit) {
            repo.write_remote_ref(&set_id, &branch, &new_commit)?;
            updated_refs.push(UpdatedRef {
                set_id,
                branch,
                old_commit,
                new_commit,
            });
        }
    }

    Ok((
        FetchReport {
            repo_id: remote_repo.repo_id,
            sets_checked,
            updated_refs,
            objects_fetched,
            requests,
        },
        remote_repo,
    ))
}

/// Fetches updates from any [`RemoteBackend`] and applies them safely:
///
/// - Fast-forwards and materialises the working file in place **only** when the
///   local branch is clean (no uncommitted/unpushed edits, not diverged) AND
///   not currently open in the DAW (`is_open`).
/// - Otherwise preserves local work untouched and writes the remote version to a
///   sibling `<stem> @hub-<YYYY-MM-DD>.<ext>` file (adding a numeric suffix if
///   needed, created exclusively with `create_new`).
pub fn pull_from(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    options: &PullOptions,
    is_open: impl Fn(&Path) -> bool,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<PullReport, SyncError> {
    repo.check_no_operation_in_progress()?;
    let (fetch_report, remote_repo) =
        fetch_from_inner(repo, remote, options.set.as_deref(), progress)?;
    let binding = remote.binding_key();
    let default_ext = repo
        .daw()
        .set_extensions()
        .first()
        .copied()
        .unwrap_or("als");
    let date = options
        .date_override
        .clone()
        .unwrap_or_else(today_utc_yyyy_mm_dd);

    let mut outcomes = Vec::new();
    let mut sample_refs = Vec::new();
    let mut ff_branches: Vec<(String, i64, String, ObjectId, ObjectId)> = Vec::new();

    for set in &remote_repo.sets {
        if let Some(filter) = options.set.as_deref()
            && set.set_id != filter
        {
            continue;
        }
        if check_set_id(&set.set_id).is_err() {
            continue;
        }
        let local_sets = repo.sets()?;
        let local_main_rel = local_sets.get(&set.set_id).cloned();
        let main_rel = match &local_main_rel {
            Some(rel) => rel.clone(),
            None => {
                let rel = set.effective_relative_path(default_ext);
                if !is_safe_set_rel(&rel, repo.daw()) {
                    continue;
                }
                rel
            }
        };

        let mut ordered: Vec<_> = set.branches.iter().collect();
        ordered.sort_by(|a, b| {
            let a_main = a.name != MAIN_BRANCH;
            let b_main = b.name != MAIN_BRANCH;
            (a_main, &a.name).cmp(&(b_main, &b.name))
        });

        for branch in ordered {
            if let Some(filter_branch) = options.branch.as_deref()
                && branch.name != filter_branch
            {
                continue;
            }
            if check_branch_name(&branch.name).is_err() {
                continue;
            }
            let Some(remote_head) = branch.head_commit else {
                continue;
            };

            let remote_commit = repo.read_commit(&remote_head)?;
            let remote_save = repo.read_save(&remote_commit.save)?;
            let local_branch_rel = repo.branch_file_path(&set.set_id, &branch.name)?;

            match local_branch_rel {
                None => {
                    // New set or new branch not tracked locally yet.
                    let rel = if branch.name == MAIN_BRANCH {
                        main_rel.clone()
                    } else {
                        branch_file_name(&main_rel, &branch.name)
                    };
                    let target = repo.root().join(&rel);
                    let bytes = repo.materialise(&remote_save)?;

                    if target.exists() {
                        let sibling = write_hub_sibling(repo.root(), &rel, &date, &bytes)?;
                        outcomes.push(PullOutcome::SiblingWritten {
                            set_id: set.set_id.clone(),
                            branch: branch.name.clone(),
                            file: target,
                            sibling,
                            reason: SiblingReason::FileExists,
                            local: None,
                            remote: remote_head,
                        });
                    } else {
                        write_new_file(&target, &bytes)?;
                        let log_saves = collect_branch_saves(repo, &remote_head, &branch.name)?;
                        let branch_rel = (branch.name != MAIN_BRANCH).then_some(rel.as_str());
                        repo.record_synced_branch(
                            &set.set_id,
                            &main_rel,
                            &branch.name,
                            branch_rel,
                            Some(&remote_head),
                            Some(&remote_head),
                            &log_saves,
                        )?;
                        record_pushed_branch(
                            repo,
                            &binding,
                            &set.set_id,
                            set.session_id,
                            &branch.name,
                            remote_head,
                            &log_saves,
                            false,
                        )?;
                        ff_branches.push((
                            set.set_id.clone(),
                            set.session_id,
                            branch.name.clone(),
                            remote_head,
                            remote_commit.save,
                        ));
                        collect_sample_refs(&remote_save, &mut sample_refs);
                        outcomes.push(PullOutcome::Created {
                            set_id: set.set_id.clone(),
                            branch: branch.name.clone(),
                            file: target,
                            commit: remote_head,
                        });
                    }
                }
                Some(working_file) => {
                    let local_head = repo.read_ref(&set.set_id, &branch.name)?;
                    if local_head == Some(remote_head) {
                        outcomes.push(PullOutcome::UpToDate {
                            set_id: set.set_id.clone(),
                            branch: branch.name.clone(),
                            commit: remote_head,
                        });
                        continue;
                    }
                    if let Some(lh) = local_head
                        && is_ancestor(repo, &remote_head, &lh)
                    {
                        outcomes.push(PullOutcome::Ahead {
                            set_id: set.set_id.clone(),
                            branch: branch.name.clone(),
                            local: lh,
                            remote: remote_head,
                        });
                        continue;
                    }

                    let can_ff = match local_head {
                        Some(lh) => is_ancestor(repo, &lh, &remote_head),
                        None => {
                            !working_file.exists()
                                && repo.log(&set.set_id, &branch.name)?.is_empty()
                        }
                    };
                    let is_clean = can_ff
                        && working_file_is_clean(
                            repo,
                            &set.set_id,
                            &branch.name,
                            local_head.as_ref(),
                            &working_file,
                        )?;
                    let open = is_open(&working_file);

                    let bytes = repo.materialise(&remote_save)?;
                    if can_ff && is_clean && !open {
                        crate::atomic::write(&working_file, &bytes)
                            .map_err(|e| RepoError::Io(e.to_string()))?;
                        let added_saves = collect_saves_between(
                            repo,
                            local_head.as_ref(),
                            &remote_head,
                            &branch.name,
                        )?;
                        let rel = working_file
                            .strip_prefix(repo.root())
                            .ok()
                            .and_then(|p| p.to_str())
                            .map(|s| s.replace('\\', "/"));
                        let branch_rel = (branch.name != MAIN_BRANCH)
                            .then_some(rel.as_deref())
                            .flatten();
                        repo.record_synced_branch(
                            &set.set_id,
                            &main_rel,
                            &branch.name,
                            branch_rel,
                            Some(&remote_head),
                            Some(&remote_head),
                            &added_saves,
                        )?;
                        record_pushed_branch(
                            repo,
                            &binding,
                            &set.set_id,
                            set.session_id,
                            &branch.name,
                            remote_head,
                            &added_saves,
                            false,
                        )?;
                        ff_branches.push((
                            set.set_id.clone(),
                            set.session_id,
                            branch.name.clone(),
                            remote_head,
                            remote_commit.save,
                        ));
                        collect_sample_refs(&remote_save, &mut sample_refs);
                        outcomes.push(PullOutcome::FastForwarded {
                            set_id: set.set_id.clone(),
                            branch: branch.name.clone(),
                            file: working_file,
                            from: local_head,
                            to: remote_head,
                        });
                    } else {
                        let reason = if !can_ff && local_head.is_some() {
                            SiblingReason::Diverged
                        } else if !is_clean {
                            SiblingReason::LocalEdits
                        } else {
                            SiblingReason::OpenInDaw
                        };
                        let working_rel = working_file
                            .strip_prefix(repo.root())
                            .map(|p| p.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_else(|_| main_rel.clone());
                        let sibling = write_hub_sibling(repo.root(), &working_rel, &date, &bytes)?;
                        outcomes.push(PullOutcome::SiblingWritten {
                            set_id: set.set_id.clone(),
                            branch: branch.name.clone(),
                            file: working_file,
                            sibling,
                            reason,
                            local: local_head,
                            remote: remote_head,
                        });
                    }
                }
            }
        }
    }

    let (available_samples, samples_materialized) = if !sample_refs.is_empty() {
        let mut cb = |_| {};
        let mut fetcher = ObjectFetcher::new(remote, Some(repo.store()), &mut cb);
        let ids: Vec<ObjectId> = sample_refs.iter().map(|(_, id)| *id).collect();
        let available = fetcher.fetch_sample_leaves(&ids)?;
        fetcher.write_to_store(repo.store())?;
        let materialized = materialize_samples(repo, &sample_refs, &available)?;
        (available, materialized)
    } else {
        (HashSet::new(), 0)
    };

    if remote_repo.push_samples.pushing() {
        for (set_id, session_id, branch_name, commit, save_id) in ff_branches {
            if tip_save_samples_available(repo, Some(save_id), &available_samples)? {
                record_pushed_branch(
                    repo,
                    &binding,
                    &set_id,
                    session_id,
                    &branch_name,
                    commit,
                    &[],
                    true,
                )?;
            }
        }
    }

    Ok(PullReport {
        fetch: fetch_report,
        outcomes,
        samples_materialized,
    })
}

/// Fetches updates from the hub and applies them safely.
pub fn pull(
    repo: &Repo,
    remote: &Remote,
    options: &PullOptions,
    is_open: impl Fn(&Path) -> bool,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<PullReport, SyncError> {
    let binding = repo.remote_binding()?.ok_or(SyncError::NotBound)?;
    verify_bound_instance(remote, &binding)?;
    let http = HttpRemote::new(remote, binding.repo);
    pull_from(repo, &http, options, is_open, progress)
}

fn verify_bound_instance(remote: &Remote, binding: &RemoteBinding) -> Result<(), SyncError> {
    let bound = Instance::parse(&binding.instance)?;
    let signed_in = remote.client().instance();
    if bound != *signed_in {
        return Err(SyncError::OtherInstance {
            bound: bound.url().to_string(),
            signed_in: signed_in.url().to_string(),
        });
    }
    Ok(())
}

fn ensure_empty_destination(destination: &Path) -> Result<(), SyncError> {
    if !destination.exists() {
        return Ok(());
    }
    if !destination.is_dir() {
        return Err(SyncError::DestinationExists(destination.to_path_buf()));
    }
    let mut entries =
        fs::read_dir(destination).map_err(|e| SyncError::Repo(RepoError::Io(e.to_string())))?;
    if entries.next().is_some() {
        return Err(SyncError::DestinationExists(destination.to_path_buf()));
    }
    Ok(())
}

/// Validates that `rel` is a safe repo-relative path outside `.dit/` and
/// outside DAW-managed subfolders (`Backup/`, `Freeze/`, `Recorded/`, etc.).
fn is_safe_set_rel(rel: &str, daw: &dyn Daw) -> bool {
    let normalized = rel.replace('\\', "/");
    let path = Path::new(&normalized);
    if path.is_absolute() || normalized.starts_with('/') || normalized.is_empty() {
        return false;
    }
    let managed: Vec<String> = daw
        .managed_subfolders()
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    let mut count = 0;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let Some(name) = part.to_str() else {
                    return false;
                };
                let lower = name.to_lowercase();
                if lower == ".dit" || lower == "samples" || managed.contains(&lower) {
                    return false;
                }
                count += 1;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    count > 0
}

/// Returns `true` when `ancestor` is reachable from `descendant` along `parent`
/// and `merge_parent` links.
fn is_ancestor(repo: &Repo, ancestor: &ObjectId, descendant: &ObjectId) -> bool {
    repo.is_ancestor(ancestor, descendant)
}

/// Returns `true` when `(set_id, branch)` has no recorded uncommitted edits
/// AND its working file on disk matches `local_head` (including view-only saves
/// whose effective state matches `local_head`, delegating to `Repo::check_working_clean`).
fn working_file_is_clean(
    repo: &Repo,
    set_id: &str,
    branch: &str,
    local_head: Option<&ObjectId>,
    working_file: &Path,
) -> Result<bool, SyncError> {
    if repo.working_changed(set_id, branch)? {
        return Ok(false);
    }
    if !working_file.exists() {
        return Ok(true);
    }
    let Some(head_id) = local_head else {
        return Ok(false);
    };
    let head_commit = repo.read_commit(head_id)?;
    match repo.check_working_clean(set_id, branch, &head_commit, working_file) {
        Ok(()) => Ok(true),
        Err(RepoError::UncommittedChanges { .. }) => Ok(false),
        Err(other) => Err(other.into()),
    }
}

/// Collects the save ids of commits on `branch` ending at `head`, oldest first.
fn collect_branch_saves(
    repo: &Repo,
    head: &ObjectId,
    branch: &str,
) -> Result<Vec<ObjectId>, RepoError> {
    collect_saves_between(repo, None, head, branch)
}

/// Collects save ids for commits from `after` (exclusive) to `head` (inclusive),
/// restricted to commits made on `branch`, oldest first.
fn collect_saves_between(
    repo: &Repo,
    after: Option<&ObjectId>,
    head: &ObjectId,
    branch: &str,
) -> Result<Vec<ObjectId>, RepoError> {
    let mut saves = Vec::new();
    let mut current = Some(*head);
    let mut seen = HashSet::new();
    while let Some(id) = current {
        if after == Some(&id) || !seen.insert(id) {
            break;
        }
        let commit = repo.read_commit(&id)?;
        if commit.branch == branch {
            saves.push(commit.save);
        }
        current = commit.parent;
    }
    saves.reverse();
    // Always include the tip commit's own save so working_changed compares cleanly.
    let head_save = repo.read_commit(head)?.save;
    if saves.last() != Some(&head_save) {
        saves.push(head_save);
    }
    Ok(saves)
}

/// Writes `bytes` to `<stem> @hub-<date>.<ext>` beside `working_rel`, appending
/// `-2`, `-3`, ... until `create_new` succeeds so existing files are never overwritten.
fn write_hub_sibling(
    root: &Path,
    working_rel: &str,
    date: &str,
    bytes: &[u8],
) -> Result<PathBuf, RepoError> {
    for attempt in 1u64.. {
        let tag = if attempt == 1 {
            format!("hub-{date}")
        } else {
            format!("hub-{date}-{attempt}")
        };
        let candidate = root.join(branch_file_name(working_rel, &tag));
        match write_new_file(&candidate, bytes) {
            Ok(()) => return Ok(candidate),
            Err(RepoError::BranchFileExists(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    unreachable!("unbounded range finds a free sibling file name")
}

#[allow(clippy::too_many_arguments)]
fn record_pushed_branch(
    repo: &Repo,
    binding: &RemoteBinding,
    set_id: &str,
    session_id: i64,
    branch: &str,
    commit: ObjectId,
    saves: &[ObjectId],
    mark_samples: bool,
) -> Result<(), RepoError> {
    let mut pushed = repo
        .pushed_to(set_id, binding)?
        .unwrap_or_else(|| PushedSet {
            instance: binding.instance.clone(),
            repo_id: binding.repo,
            session_id,
            branches: BTreeMap::new(),
        });
    let entry = pushed.branches.entry(branch.to_string()).or_default();
    entry.commit = Some(commit);
    if mark_samples {
        entry.samples = Some(commit);
    }
    entry.lineage = Some(commit);
    for save in saves {
        if !entry.saves.contains(save) {
            entry.saves.push(*save);
        }
    }
    repo.write_pushed(set_id, &pushed)
}

/// Returns `true` when every tracked project sample leaf referenced by `tip_save_id`
/// was present on the hub (present in `available_samples`).
fn tip_save_samples_available(
    repo: &Repo,
    tip_save_id: Option<ObjectId>,
    available_samples: &HashSet<ObjectId>,
) -> Result<bool, RepoError> {
    let Some(save_id) = tip_save_id else {
        return Ok(false);
    };
    let save = repo.read_save(&save_id)?;
    Ok(save
        .samples
        .iter()
        .filter(|s| s.kind == SampleKind::Project)
        .filter_map(|s| s.object)
        .all(|obj| available_samples.contains(&obj)))
}

fn collect_sample_refs(save: &Save, out: &mut Vec<(String, ObjectId)>) {
    for sample in &save.samples {
        if sample.kind == SampleKind::Project
            && let (Some(rel), Some(obj)) = (&sample.relative, sample.object)
        {
            out.push((rel.clone(), obj));
        }
    }
}

/// Materialises available pushed samples into `<repo_root>/<relative>`,
/// strictly contained inside `<repo_root>/Samples/` (rejecting symlink/junction
/// escapes), streaming chunks directly to disk without buffering multi-GB files
/// in RAM, and never overwriting existing files.
fn materialize_samples(
    repo: &Repo,
    sample_refs: &[(String, ObjectId)],
    available: &HashSet<ObjectId>,
) -> Result<usize, SyncError> {
    let mut written_paths = HashSet::new();
    let mut count = 0;
    for (rel, obj_id) in sample_refs {
        if !available.contains(obj_id) {
            continue;
        }
        let SampleContainment::Inside(normalized) = check_sample_containment(repo.root(), rel)
        else {
            continue;
        };
        if !written_paths.insert(normalized.clone()) {
            continue;
        }
        let target = repo.root().join(&normalized);
        if target.exists() {
            continue;
        }
        match write_new_file_with(&target, |file| {
            repo.store()
                .copy_leaf_to_writer(obj_id, file)
                .map(|_| ())
                .map_err(RepoError::from)
        }) {
            Ok(()) => count += 1,
            Err(RepoError::BranchFileExists(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(count)
}

fn today_utc_yyyy_mm_dd() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

// Civil calendar date from days since 1970-01-01.
// Algorithm by Howard Hinnant: https://howardhinnant.github.io/date_algorithms.html#civil_from_days
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}
