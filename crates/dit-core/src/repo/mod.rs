//! The repository: a DAW project folder with `.dit/` inside it, the saves
//! recorded there each time a set's file changes, and the commits that name
//! them.
//!
//! ```text
//! .dit/
//!   config.toml        daw = "<DAW id>"
//!                      [remote] instance = "<origin>", repo = <hub repo id>   once a push has bound the repo
//!   sets.toml          [sets] <set id> = "<main file, relative to the project, `/` separated>"
//!                      [branches.<set id>] <branch> = "<branch file, likewise>"
//!   lock               the writer lock every mutating call holds
//!   objects/           the object store
//!   logs/<set id>/<branch>        save ids, one hex id per line, in recording order
//!   refs/sets/<set id>/<branch>   a commit id
//!   refs/remote/<set id>.json     what pushes have recorded for the set (`PushedSet`)
//!   time/<set id>/<branch>        the spans the set was open, a JSON object a line, sorted by start
//! ```

mod branch;
mod catchup;
mod checkout;
mod commit;
mod import;
mod layout;
mod lock;
mod merge;
mod pushed;
mod rebase;
mod refs;
mod rename;
mod samples;
mod save;
mod time;

use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::daw::{Daw, DawError};
use crate::store::{ObjectId, Store, StoreError};

pub use branch::{BranchInfo, DeletedBranch, RenamedBranch};
pub use checkout::branch_file_name;
#[cfg(feature = "remote")]
pub(crate) use checkout::{write_new_file, write_new_file_with};
#[cfg(feature = "remote")]
pub(crate) use commit::HistoryWalk;
pub use commit::{Commit, CommitKind, HistoryEntry};
#[cfg(test)]
pub(crate) use commit::{commit_read_count, reset_commit_read_count};
pub use import::{BROUGHT_IN, ImportReport, SetOutcome};
pub use layout::{PushSamples, RemoteBinding, RemoteTarget};
#[cfg(feature = "remote")]
pub(crate) use lock::{LOCK_TIMEOUT, RepoLock, acquire as acquire_lock};
pub use merge::{MergeResult, MergeState};
pub use pushed::{PendingHubOp, PushedBranch, PushedSet};
pub use rebase::{RebaseResult, RebaseState};
pub use refs::{BRANCH_NAME_MAX, check_branch_name};
#[cfg(feature = "remote")]
pub(crate) use refs::{MAIN_BRANCH, check_set_id};
#[cfg(test)]
pub(crate) use refs::{log_read_count, reset_log_read_count};
pub use rename::{RenamedSet, set_similarity};
pub use save::Save;
#[cfg(feature = "remote")]
pub(crate) use save::{SampleContainment, check_sample_containment};
pub use time::{Segment, Source, format_span};

/// Why a repo could not be opened, read or written to. Holds strings and paths
/// only, like `StoreError` and `DawError`.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum RepoError {
    #[error("repo i/o: {0}")]
    Io(String),
    #[error("{0} is not a project folder of this DAW")]
    NotAProject(PathBuf),
    #[error("no .dit repository at or above {0}")]
    NotARepo(PathBuf),
    #[error("the repo's DAW `{0}` is not registered")]
    UnknownDaw(String),
    #[error("{0} is not a set file inside this repo")]
    NotASet(PathBuf),
    #[error("no saves recorded for {0} yet")]
    NoSaves(String),
    #[error("Nothing to commit since '{since}'.")]
    NothingToCommit { since: String },
    #[error("This save holds the set file as it was written, with no document to read from it.")]
    NoDocument,
    #[error("a time segment cannot end ({end}) before it starts ({start})")]
    BadSegment { start: i64, end: i64 },
    #[error("`{0}` is not a usable branch name")]
    BadBranchName(String),
    #[error("`{0}` is not a set id")]
    BadSetId(String),
    #[error("a branch named `{0}` already exists")]
    BranchExists(String),
    #[error("no branch named `{0}`")]
    BranchNotFound(String),
    #[error("the `main` branch cannot be renamed or deleted")]
    MainBranchProtected,
    #[error("{} is currently open in the DAW; close it first", .0.display())]
    BranchOpen(PathBuf),
    #[error("{0} already exists")]
    BranchFileExists(PathBuf),
    #[error("`{0}` is already tracked by another set in this repo")]
    SetPathInUse(String),
    #[error(
        "another dit command is writing to this repo ({}); wait for it to finish and try again",
        .0.display()
    )]
    Locked(PathBuf),
    #[error("the repo's [remote] changed while dit was moving it; run the command again")]
    RemoteChanged,
    #[error(
        "{} is currently open in the DAW; close it before merging or rebasing",
        path.display()
    )]
    FileOpenInDaw { path: PathBuf },
    #[error("branches have no common ancestor")]
    NoCommonAncestor,
    #[error("a merge is already in progress; resolve and continue or abort it first")]
    MergeInProgress,
    #[error("no merge is in progress")]
    NoMergeInProgress,
    #[error("a rebase is already in progress; resolve and continue or abort it first")]
    RebaseInProgress,
    #[error("no rebase is in progress")]
    NoRebaseInProgress,
    #[error("unresolved conflicts remain: {}", keys.join(", "))]
    UnresolvedConflicts { keys: Vec<String> },
    #[error("no conflict with key `{0}`")]
    UnknownConflictKey(String),
    #[error("branch `{branch}` has uncommitted changes; commit them first")]
    UncommittedChanges { branch: String },
    #[error("branch `{0}` has no commits yet")]
    BranchHasNoCommits(String),
    #[error("cannot rebase merge commit {0}")]
    CannotRebaseMergeCommit(ObjectId),
    #[error("cannot merge or rebase branch `{0}` onto itself")]
    SameBranch(String),
    #[error("cannot {operation} on branch `{branch}`: {reason}")]
    OperationStateStale {
        operation: String,
        branch: String,
        reason: String,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Daw(#[from] DawError),
}

/// An open repo: its project folder, the DAW that reads its sets and its
/// object store.
pub struct Repo {
    /// The project folder, canonical.
    root: PathBuf,
    daw: &'static dyn Daw,
    store: Store,
    /// How long a writer waits for the repo's lock.
    lock_wait: Duration,
    /// Gives the machine name this repo's saves are recorded under, when one is recorded.
    machine: MachineName,
}

/// Looks up a machine name; asked once for each save recorded.
type MachineName = Box<dyn Fn() -> String + Send + Sync>;

impl Repo {
    /// Records this repo's saves under the name `machine` gives, asked when a save is recorded and never otherwise,
    /// in place of the name [`crate::machine::name`] gives with nothing configured.
    pub fn with_machine(mut self, machine: impl Fn() -> String + Send + Sync + 'static) -> Self {
        self.machine = Box::new(machine);
        self
    }

    fn default_machine() -> MachineName {
        Box::new(|| crate::machine::name(None))
    }

    /// The project folder.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// The DAW that reads this repo's sets.
    pub fn daw(&self) -> &'static dyn Daw {
        self.daw
    }

    /// The repo's object store.
    pub fn store(&self) -> &Store {
        &self.store
    }
}

fn io_error(error: std::io::Error) -> RepoError {
    RepoError::Io(error.to_string())
}

#[cfg(test)]
mod branch_tests;
#[cfg(test)]
mod import_tests;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
