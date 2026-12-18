//! Writing a commit out as a new branch file.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::refs::{BRANCH_NAME_MAX, MAIN_BRANCH, check_branch_name, write_sets};
use super::{Repo, RepoError, Save, io_error};
use crate::store::ObjectId;

/// `<main file stem> @<branch>.<main file extension>` beside the main file
/// named `main_rel`, relative to the project folder with `/` separators.
pub fn branch_file_name(main_rel: &str, branch: &str) -> String {
    let (dir, file) = main_rel.rsplit_once('/').unwrap_or(("", main_rel));
    let file = Path::new(file);
    let stem = file
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let name = match file.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => format!("{stem} @{branch}.{ext}"),
        None => format!("{stem} @{branch}"),
    };
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

impl Repo {
    /// The bytes of the set file as it was when `save` was recorded: the file's own bytes for a save that holds
    /// it whole, else the document encoded again.
    pub fn materialise(&self, save: &Save) -> Result<Vec<u8>, RepoError> {
        match &save.raw {
            Some(raw) => Ok(self.store.read_leaf(raw)?),
            None => Ok(self.daw.encode(&self.materialise_xml(save)?)?),
        }
    }

    /// `wanted` when it can be a new branch of the set `set_id` (no branch of that name, and no file in the way),
    /// else the first of `wanted-2`, `wanted-3`, ... that can.
    pub fn free_branch_name(&self, set_id: &str, wanted: &str) -> Result<String, RepoError> {
        check_branch_name(wanted)?;
        let sets = self.read_sets()?;
        let main_rel = sets
            .sets
            .get(set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(set_id)))?;
        let taken: Vec<String> = sets
            .branches
            .get(set_id)
            .into_iter()
            .flat_map(|branches| branches.keys().map(|name| name.to_lowercase()))
            .collect();
        let free = |name: &str| {
            let folded = name.to_lowercase();
            check_branch_name(name).is_ok()
                && folded != MAIN_BRANCH
                && !taken.contains(&folded)
                && !self.root.join(branch_file_name(main_rel, name)).exists()
        };
        // `fix-5` is asked for again: the next is `fix-6`, not `fix-2` or `fix-5-2`.
        let (stem, start) = match wanted.rsplit_once('-') {
            Some((stem, count))
                if !stem.is_empty()
                    && !count.is_empty()
                    && count.bytes().all(|b| b.is_ascii_digit()) =>
            {
                let next = count
                    .parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_add(1))
                    .map_or(2, |n| n.max(2));
                (stem, next)
            }
            _ => (wanted, 2),
        };
        std::iter::once(wanted.to_string())
            .chain((start..).map(|n| {
                let suffix = format!("-{n}");
                let max_stem = BRANCH_NAME_MAX.saturating_sub(suffix.chars().count());
                let truncated: String = stem.chars().take(max_stem).collect();
                let trimmed = truncated.trim_end_matches(['.', ' ']);
                format!("{trimmed}{suffix}")
            }))
            .find(|name| free(name))
            .ok_or_else(|| RepoError::BadBranchName(wanted.to_string()))
    }

    /// Writes a commit's save as the working file of a new branch `name`,
    /// beside the set's main file, and points the branch at the commit. The
    /// file is created exclusively, so nothing Live wrote is ever overwritten.
    /// No save is recorded: the next `record_save` of the new file does.
    pub fn checkout_new_branch(
        &self,
        commit_id: &ObjectId,
        name: &str,
    ) -> Result<PathBuf, RepoError> {
        let _lock = self.lock()?;
        self.check_no_operation_in_progress()?;
        check_branch_name(name)?;
        // Refs and logs are files named after the branch, and macOS and
        // Windows compare file names without case: `Main` would be `main`.
        let folded = name.to_lowercase();
        if folded == MAIN_BRANCH {
            return Err(RepoError::BadBranchName(name.to_string()));
        }
        let commit = self.read_commit(commit_id)?;
        let mut sets = self.read_sets()?;
        let main_rel = sets
            .sets
            .get(&commit.set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(&commit.set_id)))?;
        let branches = sets.branches.entry(commit.set_id.clone()).or_default();
        if let Some(existing) = branches.keys().find(|key| key.to_lowercase() == folded) {
            return Err(RepoError::BranchExists(existing.clone()));
        }

        let rel = branch_file_name(main_rel, name);
        let path = self.root.join(&rel);
        let bytes = self.materialise(&self.read_save(&commit.save)?)?;
        write_new_file(&path, &bytes)?;

        // The ref first: a ref with no `[branches]` entry is never read, so a
        // failure after it leaves nothing that blocks a retry.
        branches.insert(name.to_string(), rel);
        let recorded = self
            .write_ref_unlocked(&commit.set_id, name, commit_id)
            .and_then(|()| write_sets(&self.dit_dir(), &sets));
        if let Err(error) = recorded {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }
}

/// Writes `bytes` to a file that must not exist yet, creating any missing
/// parent directories. A half-written file is removed again.
pub(crate) fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), RepoError> {
    write_new_file_with(path, |file| file.write_all(bytes).map_err(io_error))
}

/// Streams content into a file that must not exist yet, creating any missing
/// parent directories, syncing the file and its parent directory, and removing
/// any half-written file on error.
pub(crate) fn write_new_file_with(
    path: &Path,
    write_fn: impl FnOnce(&mut fs::File) -> Result<(), RepoError>,
) -> Result<(), RepoError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => RepoError::BranchFileExists(path.to_path_buf()),
            _ => io_error(error),
        })?;
    let written = write_fn(&mut file).and_then(|()| file.sync_all().map_err(io_error));
    if let Err(error) = written {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        crate::atomic::sync_dir(parent).map_err(io_error)?;
    }
    Ok(())
}
