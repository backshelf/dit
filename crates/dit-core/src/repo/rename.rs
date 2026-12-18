//! Set rename tracking (`Repo::rename_set`) and metadata similarity scoring
//! (`set_similarity`) for detecting renamed set files.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::branch::rename_no_overwrite;
use super::checkout::branch_file_name;
use super::layout::DIT_DIR;
use super::refs::{MAIN_BRANCH, check_set_id, write_sets};
use super::{Repo, RepoError, io_error};
use crate::meta::{SetMeta, TrackKind};

/// Outcome of renaming a tracked set while keeping its `set_id` and history intact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenamedSet {
    pub set_id: String,
    pub old_rel: String,
    pub new_rel: String,
    /// `(branch_name, old_path, new_path)` for each branch file whose entry was updated.
    pub renamed_branches: Vec<(String, PathBuf, PathBuf)>,
}

impl Repo {
    /// Updates a tracked set's main working file path in `sets.toml` under
    /// `.dit/lock`, preserving its `set_id` and full save, commit, time and
    /// pushed history.
    ///
    /// When `new_main_path` does not exist on disk yet and the old main file
    /// does, the file is moved safely without overwriting any existing file.
    /// When `new_main_path` already exists on disk (e.g. saved under a new name
    /// from the DAW), it is left untouched and `sets.toml` is re-pointed to it.
    ///
    /// When `rename_branch_files` is `true`, each non-`main` branch entry under
    /// `[branches.<set_id>]` is updated to match the new stem (moving any
    /// existing branch files safely without overwriting); when `false`, existing
    /// branch file paths are preserved under the same `set_id`.
    pub fn rename_set(
        &self,
        set_id: &str,
        new_main_path: &Path,
        rename_branch_files: bool,
    ) -> Result<RenamedSet, RepoError> {
        self.rename_set_guarded(set_id, new_main_path, rename_branch_files, |_| false)
    }

    /// Like [`Repo::rename_set`], additionally refusing with [`RepoError::BranchOpen`]
    /// if `is_open` reports any working file that would be moved is currently open in the DAW.
    pub fn rename_set_guarded(
        &self,
        set_id: &str,
        new_main_path: &Path,
        rename_branch_files: bool,
        is_open: impl Fn(&Path) -> bool,
    ) -> Result<RenamedSet, RepoError> {
        let _lock = self.lock()?;
        self.check_no_operation_in_progress()?;
        check_set_id(set_id)?;
        let new_rel = self.resolve_set_rel(new_main_path)?;

        let mut sets = self.read_sets()?;
        let old_rel = sets
            .sets
            .get(set_id)
            .ok_or_else(|| RepoError::NotASet(PathBuf::from(set_id)))?
            .clone();

        if old_rel == new_rel {
            return Ok(RenamedSet {
                set_id: set_id.to_string(),
                old_rel,
                new_rel,
                renamed_branches: Vec::new(),
            });
        }

        if let Some((owner, branch)) = sets.resolve(&new_rel)
            && (owner != set_id || branch != MAIN_BRANCH)
        {
            return Err(RepoError::SetPathInUse(new_rel));
        }

        // Validate all target branch file paths before mutating disk or sets.toml.
        let planned_branches: Vec<(String, String, String)> = if rename_branch_files {
            sets.branches
                .get(set_id)
                .into_iter()
                .flat_map(|map| map.iter())
                .map(|(branch, old_b_rel)| {
                    let new_b_rel = branch_file_name(&new_rel, branch);
                    (branch.clone(), old_b_rel.clone(), new_b_rel)
                })
                .collect()
        } else {
            Vec::new()
        };

        for (_, old_b_rel, new_b_rel) in &planned_branches {
            if old_b_rel != new_b_rel {
                let target = self.root.join(new_b_rel);
                if target.exists() {
                    return Err(RepoError::BranchFileExists(target));
                }
            }
        }

        let old_main = self.root.join(&old_rel);
        let new_main = self.root.join(&new_rel);
        if !new_main.exists() && old_main.exists() && is_open(&old_main) {
            return Err(RepoError::BranchOpen(old_main));
        }
        for (_, old_b_rel, new_b_rel) in &planned_branches {
            if old_b_rel != new_b_rel {
                let old_b = self.root.join(old_b_rel);
                if old_b.exists() && is_open(&old_b) {
                    return Err(RepoError::BranchOpen(old_b));
                }
            }
        }
        let moved_main = if !new_main.exists() && old_main.exists() {
            rename_no_overwrite(&old_main, &new_main)?;
            true
        } else {
            false
        };

        let mut moved_branches: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut renamed_branches = Vec::new();
        for (branch, old_b_rel, new_b_rel) in &planned_branches {
            let old_b = self.root.join(old_b_rel);
            let new_b = self.root.join(new_b_rel);
            if old_b_rel != new_b_rel && old_b.exists() {
                if let Err(error) = rename_no_overwrite(&old_b, &new_b) {
                    rollback_moves(
                        &moved_branches,
                        moved_main.then_some((&old_main, &new_main)),
                    );
                    return Err(error);
                }
                moved_branches.push((old_b.clone(), new_b.clone()));
            }
            renamed_branches.push((branch.clone(), old_b, new_b));
        }

        sets.sets.insert(set_id.to_string(), new_rel.clone());
        if rename_branch_files && let Some(map) = sets.branches.get_mut(set_id) {
            for (branch, _, new_b_rel) in planned_branches {
                map.insert(branch, new_b_rel);
            }
        }
        if let Err(error) = write_sets(&self.dit_dir(), &sets) {
            rollback_moves(
                &moved_branches,
                moved_main.then_some((&old_main, &new_main)),
            );
            return Err(error);
        }

        Ok(RenamedSet {
            set_id: set_id.to_string(),
            old_rel,
            new_rel,
            renamed_branches,
        })
    }

    /// Reverts a set's recorded relative path in `sets.toml` without moving files on disk.
    /// Used to roll back metadata-only renames (e.g. an aborted `dit commit --rename-of`).
    pub fn restore_set_path(&self, set_id: &str, old_rel: &str) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        check_set_id(set_id)?;
        let mut sets = self.read_sets()?;
        if !sets.sets.contains_key(set_id) {
            return Err(RepoError::NotASet(PathBuf::from(set_id)));
        }
        sets.sets.insert(set_id.to_string(), old_rel.to_string());
        write_sets(&self.dit_dir(), &sets)
    }

    /// Resolves `path` (absolute or relative to the repo root) to a clean
    /// `/`-separated relative path inside the repo, outside `.dit/`, with a
    /// known DAW set extension. Unlike `locate_set`, the target need not exist
    /// on disk yet.
    fn resolve_set_rel(&self, path: &Path) -> Result<String, RepoError> {
        let not_a_set = || RepoError::NotASet(path.to_path_buf());
        let rel = if path.is_absolute() {
            let mut existing = path;
            let mut tail = Vec::new();
            while !existing.exists() {
                let name = existing.file_name().ok_or_else(not_a_set)?;
                tail.push(name.to_os_string());
                existing = existing.parent().ok_or_else(not_a_set)?;
            }
            let mut resolved = existing.canonicalize().map_err(io_error)?;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            resolved
                .strip_prefix(&self.root)
                .map_err(|_| not_a_set())?
                .to_path_buf()
        } else {
            path.to_path_buf()
        };

        let mut parts = Vec::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => {
                    let s = part.to_str().ok_or_else(not_a_set)?;
                    parts.push(s);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(not_a_set());
                }
            }
        }
        if parts.is_empty() || parts[0] == DIT_DIR {
            return Err(not_a_set());
        }

        let extension = Path::new(parts[parts.len() - 1])
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_lowercase)
            .ok_or_else(not_a_set)?;
        let known = self
            .daw
            .set_extensions()
            .iter()
            .any(|candidate| candidate.to_lowercase() == extension);
        if !known {
            return Err(not_a_set());
        }
        if self.root.join(parts.join("/")).is_dir() {
            return Err(not_a_set());
        }
        Ok(parts.join("/"))
    }
}

fn rollback_moves(moved_branches: &[(PathBuf, PathBuf)], moved_main: Option<(&PathBuf, &PathBuf)>) {
    for (old, new) in moved_branches.iter().rev() {
        let _ = rename_no_overwrite(new, old);
    }
    if let Some((old, new)) = moved_main {
        let _ = rename_no_overwrite(new, old);
    }
}

/// Computes a `[0.0, 1.0]` similarity score between two sets' parsed metadata
/// for rename detection, comparing track names, device chains, tempo, musical
/// key and time signature.
///
/// Components absent from both sets are excluded from the denominator so
/// partial metadata still scores consistently; two empty metas score `0.0`.
pub fn set_similarity(old_meta: &SetMeta, new_meta: &SetMeta) -> f32 {
    const W_TRACKS: f32 = 0.40;
    const W_DEVICES: f32 = 0.30;
    const W_TEMPO: f32 = 0.15;
    const W_KEY: f32 = 0.10;
    const W_TIME_SIG: f32 = 0.05;

    let mut weighted_sum = 0.0f32;
    let mut weight_total = 0.0f32;

    if let Some(score) = track_name_similarity(old_meta, new_meta) {
        weighted_sum += score * W_TRACKS;
        weight_total += W_TRACKS;
    }
    if let Some(score) = device_chain_similarity(old_meta, new_meta) {
        weighted_sum += score * W_DEVICES;
        weight_total += W_DEVICES;
    }
    if let Some(score) = tempo_similarity(old_meta.tempo.as_deref(), new_meta.tempo.as_deref()) {
        weighted_sum += score * W_TEMPO;
        weight_total += W_TEMPO;
    }
    if let Some(score) = key_similarity(old_meta, new_meta) {
        weighted_sum += score * W_KEY;
        weight_total += W_KEY;
    }
    if let Some(score) = string_eq_similarity(
        old_meta.time_signature.as_deref(),
        new_meta.time_signature.as_deref(),
    ) {
        weighted_sum += score * W_TIME_SIG;
        weight_total += W_TIME_SIG;
    }

    if weight_total == 0.0 {
        0.0
    } else {
        (weighted_sum / weight_total).clamp(0.0, 1.0)
    }
}

fn track_names(meta: &SetMeta) -> HashSet<String> {
    let Some(structure) = &meta.structure else {
        return HashSet::new();
    };
    let has_non_master = structure
        .tracks
        .iter()
        .any(|track| track.kind != TrackKind::Master);
    structure
        .tracks
        .iter()
        .filter(|track| !has_non_master || track.kind != TrackKind::Master)
        .map(|track| track.name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .collect()
}

fn track_name_similarity(a: &SetMeta, b: &SetMeta) -> Option<f32> {
    jaccard_opt(&track_names(a), &track_names(b))
}

fn device_signatures(meta: &SetMeta) -> (HashSet<(String, String)>, HashSet<String>) {
    let Some(structure) = &meta.structure else {
        return (HashSet::new(), HashSet::new());
    };
    let mut pairs = HashSet::new();
    let mut devices = HashSet::new();
    for track in &structure.tracks {
        let track_name = track.name.trim().to_lowercase();
        for device in &track.devices {
            let dev = device.trim().to_lowercase();
            if !dev.is_empty() {
                pairs.insert((track_name.clone(), dev.clone()));
                devices.insert(dev);
            }
        }
    }
    (pairs, devices)
}

fn device_chain_similarity(a: &SetMeta, b: &SetMeta) -> Option<f32> {
    let (a_pairs, a_devs) = device_signatures(a);
    let (b_pairs, b_devs) = device_signatures(b);
    let dev_sim = jaccard_opt(&a_devs, &b_devs)?;
    let pair_sim = jaccard_opt(&a_pairs, &b_pairs).unwrap_or(dev_sim);
    Some(0.5 * pair_sim + 0.5 * dev_sim)
}

fn jaccard_opt<T: Eq + std::hash::Hash>(a: &HashSet<T>, b: &HashSet<T>) -> Option<f32> {
    let union = a.union(b).count();
    if union == 0 {
        return None;
    }
    let intersection = a.intersection(b).count();
    Some(intersection as f32 / union as f32)
}

fn tempo_similarity(a: Option<&str>, b: Option<&str>) -> Option<f32> {
    let parse = |s: Option<&str>| s.and_then(|v| v.trim().parse::<f64>().ok());
    match (parse(a), parse(b)) {
        (None, None) => None,
        (Some(x), Some(y)) => {
            let diff = (x - y).abs();
            if diff <= 0.01 {
                Some(1.0)
            } else if diff < 5.0 {
                Some((1.0 - diff / 5.0) as f32)
            } else {
                Some(0.0)
            }
        }
        _ => Some(0.0),
    }
}

fn key_similarity(a: &SetMeta, b: &SetMeta) -> Option<f32> {
    let norm = |s: Option<&str>| s.map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());
    let (a_root, a_scale) = (norm(a.root_note.as_deref()), norm(a.scale.as_deref()));
    let (b_root, b_scale) = (norm(b.root_note.as_deref()), norm(b.scale.as_deref()));
    if a_root.is_none() && b_root.is_none() && a_scale.is_none() && b_scale.is_none() {
        return None;
    }
    let root_match = a_root.is_some() && a_root == b_root;
    let scale_match = a_scale.is_some() && a_scale == b_scale;
    Some(match (root_match, scale_match) {
        (true, true) => 1.0,
        (true, false) if a_scale.is_none() && b_scale.is_none() => 1.0,
        (true, false) => 0.5,
        (false, true) => 0.25,
        (false, false) => 0.0,
    })
}

fn string_eq_similarity(a: Option<&str>, b: Option<&str>) -> Option<f32> {
    let norm = |s: Option<&str>| s.map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());
    match (norm(a), norm(b)) {
        (None, None) => None,
        (Some(x), Some(y)) if x == y => Some(1.0),
        _ => Some(0.0),
    }
}
