//! Pushing a repo to its hub repo, and what a push would send.
//!
//! Per set and branch a push sends the saves the hub has not recorded (metadata only), then the commits it has not
//! recorded, oldest first, in runs: each run asks which of its saves' objects the repo lacks, uploads those in packs,
//! then records the run's commits. `.dit/refs/remote/<set id>.json` gains each step only after the hub has answered
//! it with a 2xx, and every step is idempotent on the hub, so a push that stops halfway leaves only work the next push
//! repeats.
//!
//! When the hub repo takes samples, a second phase follows a branch's commits: each commit's sample objects, oldest
//! commit first, under their own cursor (`PushedBranch::samples`). A commit is whole on the hub without its samples,
//! so a sample the hub refuses never undoes the commit. A refusal for the storage cap (a 413 coded `storage_limit`)
//! ends the push with [`PushError::StorageLimit`], after what the phase completed is recorded; any other refusal is
//! an ordinary error.
//!
//! The saves of a branch go with the time this machine had the set open, as spans under their own cursor
//! (`PushedBranch::segments_through`); the hub upserts them. After a branch's commits, the lineage phase sends each
//! commit's own Save and its Commit object, asked for with `missing` and uploaded like any object, then posts the
//! commit again naming them (`PushedBranch::lineage`). A cursor that is unset starts at the first commit, so a repo
//! pushed before the phase existed fills in on its next push.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use serde::Serialize;
use thiserror::Error;

use super::backend::Remote as RemoteBackend;
use super::http::HttpRemote;
use super::hub::{CommitItem, CommitSave, Stored};
use super::pack::{LeafObjects, PackError, packs, save_objects_cached};
use super::{Instance, Remote, RemoteError};
use crate::repo::{HistoryEntry, MAIN_BRANCH, PushedBranch, PushedSet, Repo, RepoError, Segment};
use crate::store::{ObjectId, ObjectKind, StoreError};

mod bind;
mod order;
mod status;

use bind::{adopt, replay_pending_hub_ops};
pub use bind::{pushes_samples, set_push_samples, set_push_samples_on, signed_in_to};
use order::{branch_order, ensure_commit_pushed, is_commit_pushed, pending_commits};
pub use status::pending;
use status::sample_leaves;

/// The most time spans one `POST /segments` carries.
const SEGMENTS_PER_POST: usize = 500;

/// What to push.
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    /// One set, by id; every set when `None`.
    pub set: Option<String>,
    /// Stop after the sets and commits: send no sample objects, whatever the hub repo's setting. What `dit commit`'s
    /// push does, so a slow or refused sample never holds a commit back.
    pub skip_samples: bool,
    /// Send only the saves, and the time spans beside them: no commits, no lineage and no samples, and no request
    /// that asks the hub about the repo. What the dit app sends after each save, so a save reaches the hub in
    /// seconds whatever else is waiting.
    pub saves_only: bool,
}

/// What a push sent.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushReport {
    /// The project and hub repo this push bound the repo to; absent when it was already bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound: Option<Bound>,
    /// The branches the push sent saves or commits of, in push order.
    pub branches: Vec<BranchPush>,
}

/// The hub repo a first push created and bound the repo to.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bound {
    pub project: String,
    pub repo_id: i64,
}

/// What a push sent of one branch.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchPush {
    pub set_id: String,
    pub branch: String,
    pub saves: usize,
    pub commits: usize,
    /// Objects uploaded that are new to the hub: no repo on the instance held them.
    pub objects_stored: usize,
    /// Objects uploaded that the hub already held, for this repo or another one.
    pub objects_known: usize,
    /// Objects the hub linked to this repo without an upload, because a repo of a project the caller is in held them.
    pub objects_claimed: usize,
    /// Time spans sent: this machine's, of the branch's set. Never the reason a branch is listed in a report.
    #[serde(skip_serializing_if = "is_zero")]
    pub segments: usize,
    /// Commits whose own Save and Commit objects the lineage phase sent and linked.
    #[serde(skip_serializing_if = "is_zero")]
    pub lineage: usize,
    /// The sample phase; empty when the hub repo does not take samples or the push skipped them.
    #[serde(skip_serializing_if = "SamplesPush::is_empty")]
    pub samples: SamplesPush,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// What the sample phase of one branch sent.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SamplesPush {
    /// Commits whose samples the hub now holds.
    pub commits: usize,
    /// Sample objects uploaded that are new to the hub.
    pub objects_stored: usize,
    /// Sample objects uploaded that the hub already held.
    pub objects_known: usize,
    /// Sample objects linked without an upload.
    pub objects_claimed: usize,
}

impl SamplesPush {
    pub(super) fn is_empty(&self) -> bool {
        *self == SamplesPush::default()
    }
}

/// What the next push of one branch would send.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub set_id: String,
    pub branch: String,
    pub saves: usize,
    pub commits: usize,
    /// Commits whose sample objects the next push would send, when the hub repo is known to take samples.
    pub samples: usize,
}

/// Why a push stopped. Each message is the one line the cli prints.
#[derive(Debug, Error)]
pub enum PushError {
    #[error("This repo pushes to {bound}; dit is signed in to {signed_in}. Run dit login {bound}.")]
    OtherInstance { bound: String, signed_in: String },
    /// The instance the repo is bound to answers with a redirect. Signing in at `moved_to` does not move the
    /// binding on its own; `rebind` does. `moved_to` is the origin of the redirect's location, when that is an
    /// instance address.
    #[error("This repo pushes to {bound}, which redirects {}", redirect_advice(.moved_to))]
    BoundRedirected {
        bound: String,
        moved_to: Option<String>,
    },
    #[error(
        "You're in several projects ({}). Specify a project with --project <name> via your hub integration (for example, dit <hub> push --project <name>).",
        .0.join(", ")
    )]
    SeveralProjects(Vec<String>),
    #[error("You have no projects on {host}.")]
    NoProjects { host: String },
    #[error("No project named {name} on {host}.")]
    NoSuchProject { name: String, host: String },
    #[error("This repo has no set {0}.")]
    NoSuchSet(String),
    #[error(
        "This repo is not bound to a remote. Run dit remote add <path> or bind it with a hub integration first."
    )]
    NotBound,
    /// A branch checked out from a commit of `fork`, which cannot be pushed before it: `fork` is not a branch of the
    /// set any more, or it was itself checked out from `branch`.
    #[error(
        "Can't push branch {branch}: it was checked out from branch {fork}, which can't be pushed before it."
    )]
    UnpushableFork { branch: String, fork: String },
    #[error("Can't reach {host}. Saved here; dit push when it's back.")]
    Unreachable { host: String },
    #[error("{host} took too long to answer. Saved here; dit push to try again.")]
    TimedOut { host: String },
    /// A sample pack the hub refused as over a storage cap. The push stopped there with `message`, the hub's own
    /// words; `report` is what it sent before: the commits are on the hub, the refused commit's samples and every
    /// later commit's stay pending.
    #[error("{message}")]
    StorageLimit {
        message: String,
        report: Box<PushReport>,
    },
    #[error(transparent)]
    Remote(RemoteError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    Pack(#[from] PackError),
    /// The observer of the push asked it to stop. What the hub confirmed before stays recorded, and a pack that
    /// reached it stays there.
    #[error("The push was stopped.")]
    Stopped,
}

impl From<RemoteError> for PushError {
    fn from(error: RemoteError) -> Self {
        match error {
            RemoteError::Unreachable { host, .. } => PushError::Unreachable { host },
            RemoteError::TimedOut { host } => PushError::TimedOut { host },
            other => PushError::Remote(other),
        }
    }
}

impl From<StoreError> for PushError {
    fn from(error: StoreError) -> Self {
        PushError::Repo(error.into())
    }
}

/// Maximum commits sent in one `POST /repos/:id/commits` request (matches server `.max(500)`).
pub(super) const MAX_COMMITS_PER_BATCH: usize = 500;
/// Maximum saves listed in one commit or commit batch (matches server `.max(2000)`).
pub(super) const MAX_SAVES_PER_BATCH: usize = 2_000;
/// Maximum sample objects listed in one commit or commit batch (matches server `.max(10000)`).
pub(super) const MAX_SAMPLE_OBJECTS_PER_BATCH: usize = 10_000;
/// Maximum listed objects per commit batch (matches server `.max(100000)`).
pub(super) const MAX_OBJECTS_PER_BATCH: usize = 100_000;

/// How a push splits its requests.
pub(super) struct Batching {
    /// Saves per `POST /saves`: a save's metadata can be large, and the hub caps a JSON body.
    pub(super) saves: usize,
    /// Object ids a run of commits may list before the next commit starts a new run; a run holds at least one
    /// commit whatever it lists.
    pub(super) run_objects: usize,
    /// Maximum commits per `POST /commits` request.
    pub(super) commits: usize,
    /// Maximum saves across a commit batch (and per individual commit).
    pub(super) commit_saves: usize,
    /// Maximum sample objects across a commit batch (and per individual commit).
    pub(super) sample_objects: usize,
}

pub(super) const BATCHING: Batching = Batching {
    saves: 200,
    run_objects: MAX_OBJECTS_PER_BATCH,
    commits: MAX_COMMITS_PER_BATCH,
    commit_saves: MAX_SAVES_PER_BATCH,
    sample_objects: MAX_SAMPLE_OBJECTS_PER_BATCH,
};

/// The message the hub's commit refusal starts with when the repo lacks objects a commit lists.
const OBJECTS_NOT_HELD: &str = "Objects not held by this repo";

/// The `code` of the hub's 413 for an upload over a storage cap.
const STORAGE_LIMIT_CODE: &str = "storage_limit";

/// What a push reports to its observer, which can stop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushProgress {
    /// The push is about to start a step: a chunk of saves, a run of commits, a lineage batch or a pack.
    Between,
    /// A pack of `bytes` bytes reached the hub and the hub stored it.
    Uploaded { bytes: u64 },
}

/// Pushes the repo's sets, or the one `options.set` names, to any [`RemoteBackend`].
pub fn push_to(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    options: &PushOptions,
) -> Result<PushReport, PushError> {
    push_to_observed(repo, remote, options, &mut |_| ControlFlow::Continue(()))
}

/// [`push_to`] with a progress observer that can cancel between steps.
pub fn push_to_observed(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    options: &PushOptions,
    observer: &mut dyn FnMut(PushProgress) -> ControlFlow<()>,
) -> Result<PushReport, PushError> {
    push_backend_batched(repo, remote, options, &BATCHING, observer, None)
}

/// Pushes the repo's sets, or the one `options.set` names, to its bound hub repo. Stops at the
/// first error; what the hub confirmed before it stays recorded.
pub fn push(repo: &Repo, remote: &Remote, options: &PushOptions) -> Result<PushReport, PushError> {
    push_observed(repo, remote, options, &mut |_| ControlFlow::Continue(()))
}

/// [`push`], telling `observer` before each step and after each pack the hub stored. An observer that returns
/// `ControlFlow::Break` ends the push at once with [`PushError::Stopped`]; what the hub confirmed up to then stays
/// recorded, exactly as for any other early error.
pub fn push_observed(
    repo: &Repo,
    remote: &Remote,
    options: &PushOptions,
    observer: &mut dyn FnMut(PushProgress) -> ControlFlow<()>,
) -> Result<PushReport, PushError> {
    push_observed_batched(repo, remote, options, &BATCHING, observer)
}

/// [`push`] with its requests split by `batching` and an observer that never stops it.
#[cfg(test)]
pub(super) fn push_batched(
    repo: &Repo,
    remote: &Remote,
    options: &PushOptions,
    batching: &Batching,
) -> Result<PushReport, PushError> {
    push_observed_batched(repo, remote, options, batching, &mut |_| {
        ControlFlow::Continue(())
    })
}

fn push_observed_batched(
    repo: &Repo,
    remote: &Remote,
    options: &PushOptions,
    batching: &Batching,
    observer: &mut dyn FnMut(PushProgress) -> ControlFlow<()>,
) -> Result<PushReport, PushError> {
    let binding = repo.remote_binding()?.ok_or(PushError::NotBound)?;
    let bound_instance = signed_in_to(remote, &binding)?;
    let http = HttpRemote::new(remote, binding.repo);
    push_backend_batched(repo, &http, options, batching, observer, None).map_err(
        |error| match error {
            PushError::Remote(RemoteError::Redirected { location, .. }) => {
                PushError::BoundRedirected {
                    bound: bound_instance.url().to_string(),
                    moved_to: Instance::parse(&location)
                        .ok()
                        .map(|instance| instance.url().to_string()),
                }
            }
            other => other,
        },
    )
}

fn redirect_advice(moved_to: &Option<String>) -> String {
    match moved_to {
        Some(origin) => format!(
            "to {origin}. If the instance moved, run dit login {origin}, then dit remote set {origin}."
        ),
        None => "elsewhere.".to_string(),
    }
}

struct PushPlan {
    sets: std::collections::BTreeMap<String, String>,
    orders: Vec<(String, Vec<String>)>,
}

fn plan_push_sets(repo: &Repo, set_filter: Option<&str>) -> Result<PushPlan, PushError> {
    let sets = repo.sets()?;
    let set_ids: Vec<String> = match set_filter {
        Some(id) => {
            if !sets.contains_key(id) {
                return Err(PushError::NoSuchSet(id.to_string()));
            }
            vec![id.to_string()]
        }
        None => sets.keys().cloned().collect(),
    };
    let orders = set_ids
        .into_iter()
        .map(|set_id| {
            let branches = branch_order(repo, &set_id)?;
            Ok((set_id, branches))
        })
        .collect::<Result<Vec<_>, PushError>>()?;
    Ok(PushPlan { sets, orders })
}

/// Pushes to `remote` through the generic [`RemoteBackend`] trait.
fn push_backend_batched(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    options: &PushOptions,
    batching: &Batching,
    observer: &mut dyn FnMut(PushProgress) -> ControlFlow<()>,
    bound: Option<Bound>,
) -> Result<PushReport, PushError> {
    // Before any request: a branch that cannot be pushed refuses the push while nothing is changed on the remote.
    let PushPlan { sets, orders } = plan_push_sets(repo, options.set.as_deref())?;
    let binding = remote.binding_key();

    let mut report = PushReport {
        bound,
        branches: Vec::new(),
    };
    let send_samples = if options.saves_only {
        false
    } else {
        let setting = remote.inspect()?.push_samples;
        repo.cache_push_samples(setting)?;
        setting.pushing() && !options.skip_samples
    };
    let mut shared = Shared::new(observer);
    if !options.saves_only {
        replay_pending_hub_ops(repo, remote, &binding, options.set.as_deref())?;
    }
    for (set_id, branches) in orders {
        let mut pushed = match repo.pushed_to(&set_id, &binding)? {
            Some(pushed) => pushed,
            None => adopt(repo, remote, &binding, &set_id, &sets[&set_id])?,
        };
        for branch in branches {
            let mut push = BranchPush {
                set_id: set_id.clone(),
                branch,
                saves: 0,
                commits: 0,
                objects_stored: 0,
                objects_known: 0,
                objects_claimed: 0,
                segments: 0,
                lineage: 0,
                samples: SamplesPush::default(),
            };
            let history = push_branch(
                repo,
                remote,
                &mut pushed,
                &mut push,
                batching,
                &mut shared,
                options.saves_only,
                &mut report.branches,
            )?;
            if !options.saves_only {
                push_lineage(
                    repo,
                    remote,
                    &mut pushed,
                    &mut push,
                    &history,
                    batching,
                    &mut shared,
                )?;
            }
            let refusal = if send_samples {
                push_samples(
                    repo,
                    remote,
                    &mut pushed,
                    &mut push,
                    &history,
                    batching,
                    &mut shared,
                )?
            } else {
                None
            };
            record_branch_push(&mut report.branches, push);
            if let Some(message) = refusal {
                return Err(PushError::StorageLimit {
                    message,
                    report: Box::new(report),
                });
            }
        }
    }
    Ok(report)
}

pub(super) fn record_branch_push(branches: &mut Vec<BranchPush>, update: BranchPush) {
    if update.saves == 0 && update.commits == 0 && update.lineage == 0 && update.samples.is_empty()
    {
        return;
    }
    if let Some(existing) = branches
        .iter_mut()
        .find(|b| b.set_id == update.set_id && b.branch == update.branch)
    {
        existing.saves += update.saves;
        existing.commits += update.commits;
        existing.objects_stored += update.objects_stored;
        existing.objects_known += update.objects_known;
        existing.objects_claimed += update.objects_claimed;
        existing.segments += update.segments;
        existing.lineage += update.lineage;
        existing.samples.commits += update.samples.commits;
        existing.samples.objects_stored += update.samples.objects_stored;
        existing.samples.objects_known += update.samples.objects_known;
        existing.samples.objects_claimed += update.samples.objects_claimed;
    } else {
        branches.push(update);
    }
}

pub(super) type Objects = Vec<(ObjectId, ObjectKind)>;

/// Commits cut into requests respecting server batch limits: commit count, listed object ids,
/// covered saves, and sample objects.
#[derive(Default)]
pub(super) struct CommitBatch {
    items: Vec<CommitItem>,
    listed: usize,
    saves: usize,
    sample_objects: usize,
}

impl CommitBatch {
    /// Whether `item` (listing `listed` object ids) joins without the batch exceeding any of
    /// `batching`'s per-request caps (`commits <= 500`, `commit_saves <= 2000`,
    /// `sample_objects <= 10000`, `run_objects <= 100000`). A batch holds at least one commit
    /// whatever it lists.
    pub(super) fn fits(&self, item: &CommitItem, listed: usize, batching: &Batching) -> bool {
        self.items.is_empty()
            || (self.items.len() < batching.commits.max(1)
                && self.listed + listed <= batching.run_objects
                && self.saves + item.saves.len() <= batching.commit_saves.max(1)
                && self.sample_objects + item.sample_objects.len()
                    <= batching.sample_objects.max(1))
    }

    fn add(&mut self, item: CommitItem, listed: usize) {
        self.listed += listed;
        self.saves += item.saves.len();
        self.sample_objects += item.sample_objects.len();
        self.items.push(item);
    }
}

/// A run of commits sent together, with the objects their saves list, deduplicated, in the order first listed.
#[derive(Default)]
pub(super) struct Run {
    commits: CommitBatch,
    objects: Objects,
    seen: HashSet<ObjectId>,
    /// The first save of the run that lists each object.
    origins: HashMap<ObjectId, ObjectId>,
}

impl Run {
    /// `error` naming the save of the run its object was listed from, when it is an object that cannot be pushed.
    fn locate(&self, set_id: &str, error: PackError) -> PackError {
        let save = match &error {
            PackError::TooBig { id, .. } => self.origins.get(id).copied(),
            _ => None,
        };
        match save {
            Some(save) => error.at(set_id, save),
            None => error,
        }
    }

    fn add(&mut self, item: CommitItem, objects: Objects) {
        for save in &item.saves {
            for object in &save.objects {
                self.origins.entry(*object).or_insert(save.hash);
            }
        }
        self.commits.add(item, objects.len());
        for (id, kind) in objects {
            if self.seen.insert(id) {
                self.objects.push((id, kind));
            }
        }
    }
}

/// Pushes one branch's pending saves and time spans, then its pending commits run by run, recording each step the hub
/// confirms; with `saves_only` it stops after the spans. Before pushing any merge commit whose `merge_parent` has not
/// yet been uploaded, flushes the current run and pushes the merge parent's lineage first so the hub holds both parents
/// before the merge commit arrives. Returns the branch's history as it was read before the push (empty for
/// `saves_only`), which the lineage and sample phases go through.
#[allow(clippy::too_many_arguments)]
fn push_branch(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    pushed: &mut PushedSet,
    push: &mut BranchPush,
    batching: &Batching,
    shared: &mut Shared<'_>,
    saves_only: bool,
    extra_branches: &mut Vec<BranchPush>,
) -> Result<Vec<HistoryEntry>, PushError> {
    let set_id = push.set_id.clone();
    let branch = push.branch.clone();
    let (set_id, branch) = (set_id.as_str(), branch.as_str());
    // History before the log: every save a commit in this history covers is then in the log read after it. Read the
    // other way round, a save and commit recorded in between would reach the remote as a commit of an unsent save.
    let history = if saves_only {
        Vec::new()
    } else {
        repo.history(set_id, branch)?
    };
    let log = repo.log(set_id, branch)?;
    let state = pushed.branches.entry(branch.to_string()).or_default();
    let recorded = state.commit;
    let sent: HashSet<ObjectId> = state.saves.iter().copied().collect();
    let unsent: Vec<ObjectId> = log.into_iter().filter(|id| !sent.contains(id)).collect();

    let local_path = repo.root().to_string_lossy().into_owned();
    let local_filepath = if branch == MAIN_BRANCH {
        repo.sets()?
            .get(set_id)
            .map(|rel| repo.root().join(rel).to_string_lossy().into_owned())
    } else {
        None
    };

    for (chunk_idx, chunk) in unsent.chunks(batching.saves.max(1)).enumerate() {
        shared.notify(PushProgress::Between)?;
        let saves = chunk
            .iter()
            .map(|id| repo.read_save(id).map(|save| (*id, save)))
            .collect::<Result<Vec<_>, _>>()?;
        let send_paths = chunk_idx == 0;
        remote.push_saves(
            repo.store(),
            set_id,
            branch,
            &saves,
            send_paths.then_some(local_path.as_str()),
            if send_paths {
                local_filepath.as_deref()
            } else {
                None
            },
        )?;
        branch_state(pushed, branch).saves.extend_from_slice(chunk);
        repo.write_pushed(set_id, pushed)?;
        push.saves += chunk.len();
    }

    push.segments += push_segments(repo, remote, pushed, set_id, branch)?;
    if saves_only {
        return Ok(history);
    }

    let mut run = Run::default();
    for entry in pending_commits(&history, branch, recorded) {
        if let Some(parent_id) = entry.commit.parent
            && repo.read_commit(&parent_id)?.branch != branch
            && !is_commit_pushed(repo, pushed, &parent_id)?
        {
            if !run.commits.items.is_empty() {
                send_run(
                    repo,
                    remote,
                    pushed,
                    push,
                    &std::mem::take(&mut run),
                    shared,
                )?;
            }
            let mut visiting = HashSet::new();
            visiting.insert(entry.id);
            ensure_commit_pushed(
                repo,
                remote,
                pushed,
                set_id,
                parent_id,
                batching,
                shared,
                extra_branches,
                &mut visiting,
            )?;
        }
        if let Some(merge_parent) = entry.commit.merge_parent
            && !is_commit_pushed(repo, pushed, &merge_parent)?
        {
            if !run.commits.items.is_empty() {
                send_run(
                    repo,
                    remote,
                    pushed,
                    push,
                    &std::mem::take(&mut run),
                    shared,
                )?;
            }
            let mut visiting = HashSet::new();
            visiting.insert(entry.id);
            ensure_commit_pushed(
                repo,
                remote,
                pushed,
                set_id,
                merge_parent,
                batching,
                shared,
                extra_branches,
                &mut visiting,
            )?;
        }
        let (item, objects) = commit_item(repo, entry, &mut shared.leaves, batching)?;
        if !run.commits.fits(&item, objects.len(), batching) {
            send_run(
                repo,
                remote,
                pushed,
                push,
                &std::mem::take(&mut run),
                shared,
            )?;
        }
        run.add(item, objects);
    }
    if !run.commits.items.is_empty() {
        send_run(repo, remote, pushed, push, &run, shared)?;
    }
    Ok(history)
}

fn push_segments(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    pushed: &mut PushedSet,
    set_id: &str,
    branch: &str,
) -> Result<usize, PushError> {
    let state = branch_state(pushed, branch);
    if state.saves.is_empty() {
        return Ok(0);
    }
    let through = state.segments_through;
    let spans: Vec<Segment> = repo
        .segments(set_id, branch)?
        .into_iter()
        .filter(|span| through.is_none_or(|through| span.end > through))
        .collect();
    let machine = remote.machine_name();
    let mut sent = 0;
    for chunk in spans.chunks(SEGMENTS_PER_POST) {
        remote.push_segments(set_id, branch, machine, chunk)?;
        let newest = chunk.iter().map(|span| span.end).max();
        let state = branch_state(pushed, branch);
        state.segments_through = state.segments_through.max(newest);
        repo.write_pushed(set_id, pushed)?;
        sent += chunk.len();
    }
    Ok(sent)
}

/// The commit's own Save and its Commit object: what the remote links to the commit as its lineage.
pub(super) fn lineage_of(entry: &HistoryEntry) -> [(ObjectId, ObjectKind); 2] {
    [
        (entry.commit.save, ObjectKind::Save),
        (entry.id, ObjectKind::Commit),
    ]
}

/// Commits of the lineage phase waiting to be posted, with the two objects each names.
#[derive(Default)]
pub(super) struct LineageBatch {
    pub(super) commits: CommitBatch,
    pub(super) objects: Objects,
    pub(super) last: Option<ObjectId>,
}

impl LineageBatch {
    /// Asks which of the batch's objects the repo lacks, uploads those, posts the commits again naming them,
    /// then moves the cursor past the batch. A failed step leaves the cursor, and the next push redoes the batch.
    pub(super) fn flush(
        &mut self,
        repo: &Repo,
        remote: &dyn RemoteBackend,
        pushed: &mut PushedSet,
        push: &mut BranchPush,
        shared: &mut Shared<'_>,
    ) -> Result<(), PushError> {
        let batch = std::mem::take(self);
        let Some(last) = batch.last else {
            return Ok(());
        };
        shared.notify(PushProgress::Between)?;
        let ids = batch.objects.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let missing: HashSet<ObjectId> =
            remote.missing_objects(&ids)?.missing.into_iter().collect();
        let wanted = batch
            .objects
            .iter()
            .filter(|(id, _)| missing.contains(id))
            .copied()
            .collect::<Vec<_>>();
        if !wanted.is_empty() {
            upload_objects(repo, remote, &wanted, shared, |error| error)?;
        }
        if !remote.requires_lineage_before_commits() {
            remote.push_commits(&push.set_id, &push.branch, &batch.commits.items)?;
        }
        branch_state(pushed, &push.branch).lineage = Some(last);
        repo.write_pushed(&push.set_id, pushed)?;
        push.lineage += batch.commits.items.len();
        Ok(())
    }
}

/// The lineage phase: each commit of the branch after `PushedBranch::lineage`, oldest first, has its own Save and
/// Commit object asked for, uploaded when the remote lacks them, and the commit posted again naming them.
fn push_lineage(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    pushed: &mut PushedSet,
    push: &mut BranchPush,
    history: &[HistoryEntry],
    batching: &Batching,
    shared: &mut Shared<'_>,
) -> Result<(), PushError> {
    let cursor = branch_state(pushed, &push.branch).lineage;
    let mut batch = LineageBatch::default();
    for entry in pending_commits(history, &push.branch, cursor) {
        let (mut item, listed) = commit_item(repo, entry, &mut shared.leaves, batching)?;
        let lineage = lineage_of(entry);
        item.lineage_objects = lineage.iter().map(|(id, _)| *id).collect();
        if !batch.commits.fits(&item, listed.len(), batching) {
            batch.flush(repo, remote, pushed, push, shared)?;
        }
        batch.commits.add(item, listed.len());
        batch.objects.extend(lineage);
        batch.last = Some(entry.id);
    }
    batch.flush(repo, remote, pushed, push, shared)
}

/// The leaf ids of the samples the commit's own save references, listed once, in reference order. The commit's other
/// covered saves are not asked: a commit stands for the state of its own save.
fn push_samples(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    pushed: &mut PushedSet,
    push: &mut BranchPush,
    history: &[HistoryEntry],
    batching: &Batching,
    shared: &mut Shared<'_>,
) -> Result<Option<String>, PushError> {
    let cursor = branch_state(pushed, &push.branch).samples;
    let mut batch = SampleBatch::default();
    for entry in pending_commits(history, &push.branch, cursor) {
        let present_leaves: Vec<ObjectId> = sample_leaves(entry)
            .into_iter()
            .filter(|leaf| repo.store().contains(leaf))
            .collect();
        let mut objects = Objects::new();
        let mut seen = HashSet::new();
        for &leaf in &present_leaves {
            for &(id, kind) in shared.leaves.of(repo.store(), leaf)? {
                if seen.insert(id) {
                    objects.push((id, kind));
                }
            }
        }
        if !objects.is_empty() {
            let ids = objects.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            let held = remote.missing_objects(&ids)?;
            push.samples.objects_claimed += held.claimed.len();
            let missing: HashSet<ObjectId> = held.missing.into_iter().collect();
            let wanted = objects
                .iter()
                .filter(|(id, _)| missing.contains(id))
                .copied()
                .collect::<Vec<_>>();
            if !wanted.is_empty() {
                match upload_objects(repo, remote, &wanted, shared, |error| error) {
                    Ok(stored) => {
                        push.samples.objects_stored += stored.stored;
                        push.samples.objects_known += stored.known;
                    }
                    Err(PushError::Remote(RemoteError::Refused {
                        status: 413,
                        code: Some(code),
                        message,
                        ..
                    })) if code == STORAGE_LIMIT_CODE => {
                        // The commits before this one have their samples; they still get their replay.
                        batch.flush(repo, remote, pushed, push)?;
                        return Ok(Some(message));
                    }
                    Err(error) => return Err(error),
                }
            }
            let sample_chunk_size = batching.sample_objects.max(1);
            let (base_item, listed) = commit_item(repo, entry, &mut shared.leaves, batching)?;
            for chunk in present_leaves.chunks(sample_chunk_size) {
                let mut item = base_item.clone();
                item.sample_objects = chunk.to_vec();
                if !batch.commits.fits(&item, listed.len(), batching) {
                    batch.flush(repo, remote, pushed, push)?;
                }
                batch.commits.add(item, listed.len());
            }
            batch.sampled += 1;
        }
        batch.last = Some(entry.id);
    }
    batch.flush(repo, remote, pushed, push)?;
    Ok(None)
}

/// The commits whose samples are on the remote and are waiting to be posted again, with the newest commit passed (one
/// with no sample object included) the cursor moves to once the post succeeds.
#[derive(Default)]
struct SampleBatch {
    commits: CommitBatch,
    /// The commits of the batch that have sample objects.
    sampled: usize,
    last: Option<ObjectId>,
}

impl SampleBatch {
    /// Posts the batch's commits again, so the remote links the samples that landed, then moves the cursor past the
    /// batch. A failed post leaves the cursor, and the next push redoes the batch.
    fn flush(
        &mut self,
        repo: &Repo,
        remote: &dyn RemoteBackend,
        pushed: &mut PushedSet,
        push: &mut BranchPush,
    ) -> Result<(), PushError> {
        let batch = std::mem::take(self);
        if batch.commits.items.is_empty() && batch.last.is_none() {
            return Ok(());
        }
        if !batch.commits.items.is_empty() && !remote.requires_lineage_before_commits() {
            remote.push_commits(&push.set_id, &push.branch, &batch.commits.items)?;
        }
        if let Some(last) = batch.last {
            branch_state(pushed, &push.branch).samples = Some(last);
            repo.write_pushed(&push.set_id, pushed)?;
        }
        push.samples.commits += batch.sampled;
        Ok(())
    }
}

/// What a push keeps across its branches: the remote's upload limit, fetched once and only when something is
/// missing, the leaf objects each save lists, and the observer the push reports to.
pub(super) struct Shared<'o> {
    limit: Option<Option<usize>>,
    leaves: LeafObjects,
    observer: &'o mut dyn FnMut(PushProgress) -> ControlFlow<()>,
}

impl<'o> Shared<'o> {
    fn new(observer: &'o mut dyn FnMut(PushProgress) -> ControlFlow<()>) -> Self {
        Shared {
            limit: None,
            leaves: LeafObjects::default(),
            observer,
        }
    }

    /// Tells the observer `progress`; its `Break` ends the push with [`PushError::Stopped`].
    pub(super) fn notify(&mut self, progress: PushProgress) -> Result<(), PushError> {
        match (self.observer)(progress) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => Err(PushError::Stopped),
        }
    }

    /// The remote's upload limit, asked the first time it is needed.
    fn upload_limit(&mut self, remote: &dyn RemoteBackend) -> Result<Option<usize>, PushError> {
        match self.limit {
            Some(max_bytes) => Ok(max_bytes),
            None => Ok(*self.limit.insert(remote.upload_limit()?)),
        }
    }
}

fn upload_objects(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    wanted: &[(ObjectId, ObjectKind)],
    shared: &mut Shared<'_>,
    locate_err: impl Fn(PackError) -> PackError,
) -> Result<Stored, PushError> {
    if let Some(stored) = remote.push_objects_direct(repo.store(), wanted)? {
        shared.notify(PushProgress::Between)?;
        return Ok(stored);
    }
    let max_bytes = shared
        .upload_limit(remote)?
        .unwrap_or(super::pack::PACK_TARGET_BYTES);
    let mut total = Stored::default();
    for pack in packs(repo.store(), wanted, max_bytes) {
        let pack = pack.map_err(&locate_err)?;
        shared.notify(PushProgress::Between)?;
        let stored = remote.push_pack(&pack)?;
        total.stored += stored.stored;
        total.known += stored.known;
        shared.notify(PushProgress::Uploaded {
            bytes: pack.len() as u64,
        })?;
    }
    Ok(total)
}

/// The commit as the hub takes it, and every object id its saves list, in the order listed, repeats included.
///
/// Caps `saves` at `batching.commit_saves` (retaining the newest saves and always preserving
/// `commit.save`) and `sample_objects` at `batching.sample_objects` so a single commit can never
/// exceed the server's schema limits.
pub(super) fn commit_item(
    repo: &Repo,
    entry: &HistoryEntry,
    leaves: &mut LeafObjects,
    batching: &Batching,
) -> Result<(CommitItem, Objects), PushError> {
    let commit = &entry.commit;
    let max_saves = batching.commit_saves.max(1);
    let selected_saves: Vec<&(ObjectId, crate::Save)> = if entry.saves.len() <= max_saves {
        entry.saves.iter().collect()
    } else {
        let start = entry.saves.len() - max_saves;
        let tail = &entry.saves[start..];
        if tail.iter().any(|(id, _)| *id == commit.save) {
            tail.iter().collect()
        } else {
            let mut kept: Vec<&(ObjectId, crate::Save)> = Vec::with_capacity(max_saves);
            if let Some(own) = entry.saves.iter().find(|(id, _)| *id == commit.save) {
                kept.push(own);
            }
            let take = max_saves.saturating_sub(kept.len());
            kept.extend(entry.saves[entry.saves.len() - take..].iter());
            kept
        }
    };

    let mut objects = Vec::new();
    let mut saves = Vec::with_capacity(selected_saves.len());
    let mut machine = None;
    for (id, save) in selected_saves {
        if *id == commit.save {
            machine = Some(save.machine.clone());
        }
        let listed = save_objects_cached(repo.store(), save, leaves)?;
        saves.push(CommitSave {
            hash: *id,
            objects: listed.iter().map(|(id, _)| *id).collect(),
        });
        objects.extend(listed);
    }
    let machine_name = match machine {
        Some(machine) => machine,
        None => repo.read_save(&commit.save)?.machine,
    };
    let mut sample_objects = sample_leaves(entry);
    sample_objects.truncate(batching.sample_objects.max(1));
    let item = CommitItem {
        hash: entry.id,
        save_hash: commit.save,
        parent_hash: commit.parent,
        merge_parent_hash: commit.merge_parent,
        message: commit.message.clone(),
        kind: commit.kind,
        committed_at: commit.at,
        machine_name,
        saves,
        sample_objects,
        lineage_objects: Vec::new(),
    };
    Ok((item, objects))
}

/// Sends one run: the objects the hub repo lacks, in packs, then the commits; records the run's last commit once the
/// hub has it. When the hub refuses the commits for objects the repo does not hold, the run asks for the missing
/// objects, uploads them and sends the commits once more, then gives up with the hub's message.
pub(super) fn send_run(
    repo: &Repo,
    remote: &dyn RemoteBackend,
    pushed: &mut PushedSet,
    push: &mut BranchPush,
    run: &Run,
    shared: &mut Shared<'_>,
) -> Result<(), PushError> {
    shared.notify(PushProgress::Between)?;
    let mut run_objects = run.objects.clone();
    if remote.requires_lineage_before_commits() {
        let mut seen = run.seen.clone();
        for item in &run.commits.items {
            for save in &item.saves {
                if seen.insert(save.hash) {
                    run_objects.push((save.hash, ObjectKind::Save));
                }
            }
            if seen.insert(item.save_hash) {
                run_objects.push((item.save_hash, ObjectKind::Save));
            }
            if seen.insert(item.hash) {
                run_objects.push((item.hash, ObjectKind::Commit));
            }
        }
    }
    let mut asked_again = false;
    loop {
        let ids = run_objects.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let held = remote.missing_objects(&ids)?;
        push.objects_claimed += held.claimed.len();
        let missing: HashSet<ObjectId> = held.missing.into_iter().collect();
        let wanted = run_objects
            .iter()
            .filter(|(id, _)| missing.contains(id))
            .copied()
            .collect::<Vec<_>>();
        if !wanted.is_empty() {
            let stored = upload_objects(repo, remote, &wanted, shared, |error| {
                run.locate(&push.set_id, error)
            })?;
            push.objects_stored += stored.stored;
            push.objects_known += stored.known;
        }
        match remote.push_commits(&push.set_id, &push.branch, &run.commits.items) {
            Ok(()) => break,
            Err(RemoteError::Refused {
                status: 409,
                message,
                ..
            }) if !asked_again && message.starts_with(OBJECTS_NOT_HELD) => asked_again = true,
            Err(error) => return Err(error.into()),
        }
    }
    let last = run.commits.items.last().expect("a run holds a commit").hash;
    branch_state(pushed, &push.branch).commit = Some(last);
    repo.write_pushed(&push.set_id, pushed)?;
    push.commits += run.commits.items.len();
    Ok(())
}

pub(super) fn branch_state<'p>(pushed: &'p mut PushedSet, branch: &str) -> &'p mut PushedBranch {
    pushed.branches.entry(branch.to_string()).or_default()
}
