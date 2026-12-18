//! Local branch lifecycle operations: listing, creating, renaming and deleting
//! branches under the repository writer lock.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::checkout::{branch_file_name, write_new_file};
use super::refs::{MAIN_BRANCH, check_branch_name, check_set_id, write_sets};
use super::{Repo, RepoError, io_error};
use crate::store::ObjectId;

/// Summary of one active branch of a set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchInfo {
    pub name: String,
    pub head: Option<ObjectId>,
    pub save_count: usize,
    pub file: PathBuf,
    pub working_changed: bool,
}

/// Outcome of deleting a local branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedBranch {
    pub set_id: String,
    pub branch: String,
    pub file: PathBuf,
    pub file_removed: bool,
}

/// Outcome of renaming a local branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenamedBranch {
    pub set_id: String,
    pub old_name: String,
    pub new_name: String,
    pub old_file: PathBuf,
    pub new_file: PathBuf,
}

impl Repo {
    /// Absolute path to the working file of `(set_id, branch)`, or `None` when
    /// `sets.toml` does not track that set or branch.
    pub fn branch_file_path(
        &self,
        set_id: &str,
        branch: &str,
    ) -> Result<Option<PathBuf>, RepoError> {
        check_set_id(set_id)?;
        check_branch_name(branch)?;
        Ok(self
            .branch_file(set_id, branch)?
            .map(|rel| self.root.join(rel)))
    }

    /// Lists `main` followed by every active branch of `set_id` (alphabetically),
    /// with head commit, save count, working file path and working-changed status.
    pub fn list_branches(&self, set_id: &str) -> Result<Vec<BranchInfo>, RepoError> {
        check_set_id(set_id)?;
        let sets = self.read_sets()?;
        let main_rel = sets
            .sets
            .get(set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(set_id)))?;

        let mut branches = Vec::new();
        branches.push(self.branch_info(set_id, MAIN_BRANCH, main_rel)?);
        if let Some(other) = sets.branches.get(set_id) {
            for (name, rel) in other {
                branches.push(self.branch_info(set_id, name, rel)?);
            }
        }
        Ok(branches)
    }

    fn branch_info(&self, set_id: &str, branch: &str, rel: &str) -> Result<BranchInfo, RepoError> {
        Ok(BranchInfo {
            name: branch.to_string(),
            head: self.read_ref(set_id, branch)?,
            save_count: self.log(set_id, branch)?.len(),
            file: self.root.join(rel),
            working_changed: self.working_changed(set_id, branch)?,
        })
    }

    /// Creates a new branch `name` on `set_id` from `from_commit`, or from `main`'s
    /// head commit (or latest save when `main` has no commit yet) when `from_commit`
    /// is `None`. Materialises `<stem> @<branch>.<ext>` with `create_new` so an
    /// existing file is never overwritten.
    pub fn create_branch(
        &self,
        set_id: &str,
        name: &str,
        from_commit: Option<&ObjectId>,
    ) -> Result<PathBuf, RepoError> {
        let _lock = self.lock()?;
        self.check_no_operation_in_progress()?;
        check_set_id(set_id)?;
        check_branch_name(name)?;
        let folded = name.to_lowercase();
        if folded == MAIN_BRANCH {
            return Err(RepoError::BadBranchName(name.to_string()));
        }

        let mut sets = self.read_sets()?;
        let main_rel = sets
            .sets
            .get(set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(set_id)))?
            .clone();

        let (head_commit, save_id) = match from_commit {
            Some(commit_id) => {
                let commit = self.read_commit(commit_id)?;
                if commit.set_id != set_id {
                    return Err(RepoError::NotASet(PathBuf::from(set_id)));
                }
                (Some(*commit_id), commit.save)
            }
            None => match self.read_ref(set_id, MAIN_BRANCH)? {
                Some(head_id) => {
                    let head_commit = self.read_commit(&head_id)?;
                    (Some(head_id), head_commit.save)
                }
                None => {
                    let latest_save = self
                        .log(set_id, MAIN_BRANCH)?
                        .pop()
                        .ok_or_else(|| RepoError::NoSaves(format!("{set_id} on {MAIN_BRANCH}")))?;
                    (None, latest_save)
                }
            },
        };

        let branches = sets.branches.entry(set_id.to_string()).or_default();
        if let Some(existing) = branches.keys().find(|key| key.to_lowercase() == folded) {
            return Err(RepoError::BranchExists(existing.clone()));
        }

        let rel = branch_file_name(&main_rel, name);
        let path = self.root.join(&rel);
        let bytes = self.materialise(&self.read_save(&save_id)?)?;
        write_new_file(&path, &bytes)?;

        branches.insert(name.to_string(), rel);
        let recorded = (|| -> Result<(), RepoError> {
            if let Some(commit_id) = head_commit {
                self.write_ref_unlocked(set_id, name, &commit_id)?;
            }
            write_sets(&self.dit_dir(), &sets)
        })();
        if let Err(error) = recorded {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }

    /// Deletes a non-`main` branch of `set_id` under `.dit/lock`.
    ///
    /// Refuses `main` in any case and refuses when `is_open` reports the branch's
    /// working file is currently open in the DAW. Removes the branch from
    /// `sets.toml` along with its refs and save log while preserving every object
    /// in `.dit/objects/`. Removes the working file only when `remove_file` is
    /// `true`, succeeding cleanly if the file is already absent.
    pub fn delete_branch(
        &self,
        set_id: &str,
        branch: &str,
        remove_file: bool,
        is_open: impl FnOnce(&Path) -> bool,
    ) -> Result<DeletedBranch, RepoError> {
        let _lock = self.lock()?;
        self.check_no_operation_in_progress()?;
        check_set_id(set_id)?;
        check_branch_name(branch)?;
        if branch.eq_ignore_ascii_case(MAIN_BRANCH) {
            return Err(RepoError::MainBranchProtected);
        }

        let mut sets = self.read_sets()?;
        if !sets.sets.contains_key(set_id) {
            return Err(RepoError::NotASet(PathBuf::from(set_id)));
        }
        let stored_name = find_branch_key(&sets.branches, set_id, branch)
            .ok_or_else(|| RepoError::BranchNotFound(branch.to_string()))?;
        let rel = sets
            .branches
            .get(set_id)
            .and_then(|map| map.get(&stored_name))
            .cloned()
            .ok_or_else(|| RepoError::BranchNotFound(branch.to_string()))?;
        let file = self.root.join(&rel);
        if is_open(&file) {
            return Err(RepoError::BranchOpen(file));
        }

        if let Some(map) = sets.branches.get_mut(set_id) {
            map.remove(&stored_name);
            if map.is_empty() {
                sets.branches.remove(set_id);
            }
        }
        write_sets(&self.dit_dir(), &sets)?;
        self.remove_ref_unlocked(set_id, &stored_name)?;
        self.remove_remote_ref_unlocked(set_id, &stored_name)?;
        self.remove_log_unlocked(set_id, &stored_name)?;
        self.remove_time_unlocked(set_id, &stored_name)?;
        self.remove_pushed_branch_unlocked(set_id, &stored_name)?;

        let file_removed = if remove_file {
            match fs::remove_file(&file) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(io_error(error)),
            }
        } else {
            false
        };

        Ok(DeletedBranch {
            set_id: set_id.to_string(),
            branch: stored_name,
            file,
            file_removed,
        })
    }

    /// Renames a non-`main` branch of `set_id` under `.dit/lock`.
    ///
    /// Refuses `main` (source or target, any case), case-insensitive collisions
    /// with existing branches, an open working file (`is_open`), or an existing
    /// file at the target path. Updates `sets.toml`, local and remote refs, save
    /// logs, time spans and pushed records atomically under the writer lock.
    pub fn rename_branch(
        &self,
        set_id: &str,
        old_name: &str,
        new_name: &str,
        is_open: impl FnOnce(&Path) -> bool,
    ) -> Result<RenamedBranch, RepoError> {
        let _lock = self.lock()?;
        self.check_no_operation_in_progress()?;
        check_set_id(set_id)?;
        check_branch_name(old_name)?;
        check_branch_name(new_name)?;
        if old_name.eq_ignore_ascii_case(MAIN_BRANCH) || new_name.eq_ignore_ascii_case(MAIN_BRANCH)
        {
            return Err(RepoError::MainBranchProtected);
        }

        let mut sets = self.read_sets()?;
        let main_rel = sets
            .sets
            .get(set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(set_id)))?
            .clone();
        let stored_old = find_branch_key(&sets.branches, set_id, old_name)
            .ok_or_else(|| RepoError::BranchNotFound(old_name.to_string()))?;

        let new_folded = new_name.to_lowercase();
        if let Some(existing) = sets
            .branches
            .get(set_id)
            .and_then(|map| map.keys().find(|key| key.to_lowercase() == new_folded))
        {
            return Err(RepoError::BranchExists(existing.clone()));
        }

        let old_rel = sets
            .branches
            .get(set_id)
            .and_then(|map| map.get(&stored_old))
            .cloned()
            .ok_or_else(|| RepoError::BranchNotFound(old_name.to_string()))?;
        let new_rel = branch_file_name(&main_rel, new_name);
        let old_file = self.root.join(&old_rel);
        let new_file = self.root.join(&new_rel);

        if is_open(&old_file) {
            return Err(RepoError::BranchOpen(old_file));
        }
        if new_file.exists() {
            return Err(RepoError::BranchFileExists(new_file));
        }

        let moved_file = if old_file.exists() {
            rename_no_overwrite(&old_file, &new_file)?;
            true
        } else {
            false
        };

        enum MetaStep {
            Ref,
            RemoteRef,
            Log,
            Time,
            Pushed,
        }
        let mut done_meta = Vec::new();
        let updated = (|| -> Result<(), RepoError> {
            self.rename_ref_unlocked(set_id, &stored_old, new_name)?;
            done_meta.push(MetaStep::Ref);
            self.rename_remote_ref_unlocked(set_id, &stored_old, new_name)?;
            done_meta.push(MetaStep::RemoteRef);
            self.rename_log_unlocked(set_id, &stored_old, new_name)?;
            done_meta.push(MetaStep::Log);
            self.rename_time_unlocked(set_id, &stored_old, new_name)?;
            done_meta.push(MetaStep::Time);
            self.rename_pushed_branch_unlocked(set_id, &stored_old, new_name)?;
            done_meta.push(MetaStep::Pushed);
            if let Some(map) = sets.branches.get_mut(set_id) {
                map.remove(&stored_old);
                map.insert(new_name.to_string(), new_rel);
            }
            write_sets(&self.dit_dir(), &sets)
        })();
        if let Err(error) = updated {
            for step in done_meta.into_iter().rev() {
                let _ = match step {
                    MetaStep::Pushed => {
                        self.rename_pushed_branch_unlocked(set_id, new_name, &stored_old)
                    }
                    MetaStep::Time => self.rename_time_unlocked(set_id, new_name, &stored_old),
                    MetaStep::Log => self.rename_log_unlocked(set_id, new_name, &stored_old),
                    MetaStep::RemoteRef => {
                        self.rename_remote_ref_unlocked(set_id, new_name, &stored_old)
                    }
                    MetaStep::Ref => self.rename_ref_unlocked(set_id, new_name, &stored_old),
                };
            }
            if moved_file {
                let _ = rename_no_overwrite(&new_file, &old_file);
            }
            return Err(error);
        }

        Ok(RenamedBranch {
            set_id: set_id.to_string(),
            old_name: stored_old,
            new_name: new_name.to_string(),
            old_file,
            new_file,
        })
    }
}

/// Finds the stored branch key matching `branch` (exact first, then case-insensitive).
fn find_branch_key(
    branches: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    set_id: &str,
    branch: &str,
) -> Option<String> {
    let map = branches.get(set_id)?;
    if map.contains_key(branch) {
        return Some(branch.to_string());
    }
    let folded = branch.to_lowercase();
    map.keys().find(|key| key.to_lowercase() == folded).cloned()
}

/// Moves `from` to `to` without ever overwriting an existing file at `to`.
/// Uses `hard_link` + `remove_file` for atomic no-clobber semantics, falling
/// back to `create_new` copy + `remove_file` on filesystems without hard links.
pub(super) fn rename_no_overwrite(from: &Path, to: &Path) -> Result<(), RepoError> {
    if let Some(parent) = to.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    match fs::hard_link(from, to) {
        Ok(()) => {
            if let Err(error) = fs::remove_file(from) {
                let _ = fs::remove_file(to);
                return Err(io_error(error));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(RepoError::BranchFileExists(to.to_path_buf()))
        }
        Err(_) => {
            let bytes = fs::read(from).map_err(io_error)?;
            let mut dst = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(to)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::AlreadyExists => RepoError::BranchFileExists(to.to_path_buf()),
                    _ => io_error(error),
                })?;
            if let Err(error) = dst.write_all(&bytes).and_then(|()| dst.sync_all()) {
                let _ = fs::remove_file(to);
                return Err(io_error(error));
            }
            drop(dst);
            if let Err(error) = fs::remove_file(from) {
                let _ = fs::remove_file(to);
                return Err(io_error(error));
            }
            Ok(())
        }
    }
}
