//! What a push has recorded for each set: `.dit/refs/remote/<set id>.json`. A set with no file has not been adopted
//! by the hub repo yet.

use std::collections::BTreeMap;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use super::layout::{PUSHED_DIR, RemoteBinding};
use super::refs::{atomic_write, check_set_id, read_optional, remove_if_exists};
use super::save::json_error;
use super::{Repo, RepoError, io_error};
use crate::store::ObjectId;

const PENDING_HUB_OPS_FILE: &str = "pending-hub.json";

/// A set rename or branch mutation made locally while offline (or under `--no-push`) that
/// must be replayed on the hub during the next push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum PendingHubOp {
    RenameSet {
        set_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_filepath: Option<String>,
    },
    RenameBranch {
        set_id: String,
        old_name: String,
        new_name: String,
    },
    DeleteBranch {
        set_id: String,
        branch: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingHubFile {
    #[serde(default)]
    instance: String,
    #[serde(default)]
    repo_id: i64,
    #[serde(default)]
    ops: Vec<PendingHubOp>,
}

/// One set's state on the hub, as far as this repo's pushes have heard it confirmed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushedSet {
    /// The instance's origin the set was adopted on, as `Instance::url` gives it. Empty in a file written without one.
    #[serde(default)]
    pub instance: String,
    /// The hub repo the set was adopted into. Zero in a file written without one.
    #[serde(default)]
    pub repo_id: i64,
    /// The hub session that adopted the set.
    pub session_id: i64,
    #[serde(default)]
    pub branches: BTreeMap<String, PushedBranch>,
}

/// One branch's state on the hub.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushedBranch {
    /// The newest commit the hub has recorded on the branch.
    pub commit: Option<ObjectId>,
    /// The saves the hub has recorded, by id: a branch's log can gain older saves (`import_backups`), so a position
    /// in it does not say what was pushed.
    #[serde(default)]
    pub saves: Vec<ObjectId>,
    /// The newest commit whose sample objects the hub holds, the second phase of a push: every commit of the branch
    /// up to and including it has had its samples sent. `None` until a push with samples on has sent any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<ObjectId>,
    /// The newest commit whose own Save and Commit objects the hub holds and has linked to the commit: every commit
    /// of the branch up to and including it has had its lineage sent. `None` until a push has sent any, so a repo
    /// pushed before lineage existed sends its whole history's on its next push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<ObjectId>,
    /// The latest end, in milliseconds, of the time spans the hub has recorded for this machine. Spans that end
    /// after it are sent again, which extends the one still open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments_through: Option<i64>,
}

impl Repo {
    /// What pushes have recorded for a set; `None` until the hub repo has adopted it.
    pub fn pushed(&self, set_id: &str) -> Result<Option<PushedSet>, RepoError> {
        let Some(text) = read_optional(&self.pushed_path(set_id)?)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&text).map_err(json_error)?))
    }

    /// What pushes to `binding`'s hub repo have recorded for a set. A file written for another hub repo or instance,
    /// or without either, is absent: the set has not been adopted by this one.
    pub fn pushed_to(
        &self,
        set_id: &str,
        binding: &RemoteBinding,
    ) -> Result<Option<PushedSet>, RepoError> {
        Ok(self
            .pushed(set_id)?
            .filter(|pushed| pushed.repo_id == binding.repo && pushed.instance == binding.instance))
    }

    /// Replaces what pushes have recorded for a set.
    pub fn write_pushed(&self, set_id: &str, pushed: &PushedSet) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        self.write_pushed_unlocked(set_id, pushed)
    }

    pub(super) fn write_pushed_unlocked(
        &self,
        set_id: &str,
        pushed: &PushedSet,
    ) -> Result<(), RepoError> {
        let text = serde_json::to_vec_pretty(pushed).map_err(json_error)?;
        atomic_write(&self.pushed_path(set_id)?, &text)
    }

    /// Every set with a record of pushes to `binding`'s hub repo, by set id. A file written for another hub repo or
    /// instance is not among them.
    pub fn pushed_sets_to(
        &self,
        binding: &RemoteBinding,
    ) -> Result<Vec<(String, PushedSet)>, RepoError> {
        let entries = match fs::read_dir(self.dit_dir().join(PUSHED_DIR)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error(error)),
        };
        let mut sets = Vec::new();
        for entry in entries {
            let name = entry.map_err(io_error)?.file_name();
            let Some(set_id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| check_set_id(id).is_ok())
            else {
                continue;
            };
            if let Some(pushed) = self.pushed_to(set_id, binding)? {
                sets.push((set_id.to_string(), pushed));
            }
        }
        Ok(sets)
    }

    /// Gives every set file recorded for `from` (its hub repo, at its instance) the instance origin `instance`, each
    /// written atomically, and returns how many it rewrote. A file for another hub repo or instance, one already
    /// carrying `instance` among them, is left as it is. The directory is synced once the files are written, so a
    /// caller that writes something after this returns never has that outlive a file here. The caller holds the lock.
    pub(super) fn repoint_pushed_unlocked(
        &self,
        from: &RemoteBinding,
        instance: &str,
    ) -> Result<usize, RepoError> {
        let sets = self.pushed_sets_to(from)?;
        for (set_id, pushed) in &sets {
            let moved = PushedSet {
                instance: instance.to_string(),
                ..pushed.clone()
            };
            self.write_pushed_unlocked(set_id, &moved)?;
        }
        if !sets.is_empty() {
            crate::atomic::sync_dir(&self.dit_dir().join(PUSHED_DIR)).map_err(io_error)?;
        }
        Ok(sets.len())
    }

    fn pushed_path(&self, set_id: &str) -> Result<std::path::PathBuf, RepoError> {
        check_set_id(set_id)?;
        Ok(self
            .dit_dir()
            .join(PUSHED_DIR)
            .join(format!("{set_id}.json")))
    }

    /// Removes `branch` from a set's pushed record, if one exists. Caller holds the repo's lock.
    pub(super) fn remove_pushed_branch_unlocked(
        &self,
        set_id: &str,
        branch: &str,
    ) -> Result<(), RepoError> {
        let Some(mut pushed) = self.pushed(set_id)? else {
            return Ok(());
        };
        if pushed.branches.remove(branch).is_some() {
            self.write_pushed_unlocked(set_id, &pushed)?;
        }
        Ok(())
    }

    /// Renames `old_branch` to `new_branch` inside a set's pushed record, if present. Caller holds the repo's lock.
    pub(super) fn rename_pushed_branch_unlocked(
        &self,
        set_id: &str,
        old_branch: &str,
        new_branch: &str,
    ) -> Result<(), RepoError> {
        let Some(mut pushed) = self.pushed(set_id)? else {
            return Ok(());
        };
        if let Some(state) = pushed.branches.remove(old_branch) {
            pushed.branches.insert(new_branch.to_string(), state);
            self.write_pushed_unlocked(set_id, &pushed)?;
        }
        Ok(())
    }

    fn pending_hub_path(&self) -> std::path::PathBuf {
        self.dit_dir().join(PENDING_HUB_OPS_FILE)
    }

    /// Pending offline hub mutations recorded for `binding`. Operations recorded for another
    /// hub repo or instance are ignored.
    pub fn pending_hub_ops(&self, binding: &RemoteBinding) -> Result<Vec<PendingHubOp>, RepoError> {
        let Some(text) = read_optional(&self.pending_hub_path())? else {
            return Ok(Vec::new());
        };
        let file: PendingHubFile = serde_json::from_str(&text).map_err(json_error)?;
        if file.repo_id == binding.repo && file.instance == binding.instance {
            Ok(file.ops)
        } else {
            Ok(Vec::new())
        }
    }

    /// Replaces the pending offline hub mutations for `binding` (removing the file when empty).
    pub fn write_pending_hub_ops(
        &self,
        binding: &RemoteBinding,
        ops: &[PendingHubOp],
    ) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        self.write_pending_hub_ops_unlocked(binding, ops)
    }

    fn write_pending_hub_ops_unlocked(
        &self,
        binding: &RemoteBinding,
        ops: &[PendingHubOp],
    ) -> Result<(), RepoError> {
        let path = self.pending_hub_path();
        if ops.is_empty() {
            return remove_if_exists(&path);
        }
        let file = PendingHubFile {
            instance: binding.instance.clone(),
            repo_id: binding.repo,
            ops: ops.to_vec(),
        };
        let text = serde_json::to_vec_pretty(&file).map_err(json_error)?;
        atomic_write(&path, &text)
    }

    /// Appends (and coalesces) an offline hub mutation for `binding` so the next push replays it.
    pub fn queue_pending_hub_op(
        &self,
        binding: &RemoteBinding,
        op: PendingHubOp,
    ) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        let mut ops = self.pending_hub_ops(binding)?;
        match op {
            PendingHubOp::RenameSet {
                set_id,
                name,
                local_filepath,
            } => {
                ops.retain(|existing| {
                    !matches!(existing, PendingHubOp::RenameSet { set_id: id, .. } if id == &set_id)
                });
                ops.push(PendingHubOp::RenameSet {
                    set_id,
                    name,
                    local_filepath,
                });
            }
            PendingHubOp::RenameBranch {
                set_id,
                old_name,
                new_name,
            } => {
                if let Some(PendingHubOp::RenameBranch {
                    new_name: chained, ..
                }) = ops.iter_mut().rev().find(|existing| {
                    matches!(
                        existing,
                        PendingHubOp::RenameBranch {
                            set_id: id,
                            new_name: prev_new,
                            ..
                        } if id == &set_id && prev_new == &old_name
                    )
                }) {
                    *chained = new_name;
                } else {
                    ops.push(PendingHubOp::RenameBranch {
                        set_id,
                        old_name,
                        new_name,
                    });
                }
            }
            PendingHubOp::DeleteBranch { set_id, branch } => {
                if let Some(pos) = ops.iter().rposition(|existing| {
                    matches!(
                        existing,
                        PendingHubOp::RenameBranch {
                            set_id: id,
                            new_name,
                            ..
                        } if id == &set_id && new_name == &branch
                    )
                }) {
                    if let PendingHubOp::RenameBranch { old_name, .. } = ops.remove(pos) {
                        ops.push(PendingHubOp::DeleteBranch {
                            set_id,
                            branch: old_name,
                        });
                    }
                } else if !ops.iter().any(|existing| {
                    matches!(
                        existing,
                        PendingHubOp::DeleteBranch {
                            set_id: id,
                            branch: prev,
                        } if id == &set_id && prev == &branch
                    )
                }) {
                    ops.push(PendingHubOp::DeleteBranch { set_id, branch });
                }
            }
        }
        self.write_pending_hub_ops_unlocked(binding, &ops)
    }
}
