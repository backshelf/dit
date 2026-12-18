//! Store-backed `Repo` diff, clause, and detailed-diff helpers.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::{
    Clause, DetailedDiff, DiffSummary, PartKey, SectionChange, TrackChange, TrackDetail,
    device_counts, find_track, group_path, keyed, replaced_samples, scalars_for, section_name,
    summary_clauses_for_daw, track_name, track_positions,
};
use crate::daw::{PartDiff, PartDiffContext};
use crate::deep_diff::{
    DeepDiff, deep_diff_normalized, part_diff_bytes_paired, parts_effectively_equal,
};
use crate::meta::{SetMeta, StructureTrack, TrackKind};
use crate::repo::{CommitKind, Repo, RepoError, Save};
use crate::store::{PartEntry, read_leaf, read_tree_object};
use crate::tree::{LeafKind, PartKind};

fn group_name(track: &StructureTrack, meta: Option<&SetMeta>) -> Option<String> {
    let path = group_path(track, meta);
    (!path.is_empty()).then(|| path.join(" > "))
}

fn file_name_only(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
}

impl Repo {
    /// What changed from save `a` to save `b`: paired parts whose raw digest matches skip all
    /// leaf reads; paired parts differing only in `LeafKind::Blob` leaves are normalized through
    /// [`Daw::blob_diff_digest`] so volatile plugin runtime state is omitted. A save that holds
    /// its file whole has no tree: `RepoError::NoDocument`.
    pub fn diff(&self, a: &Save, b: &Save) -> Result<DiffSummary, RepoError> {
        let (a_tree_id, _) = a.document().ok_or(RepoError::NoDocument)?;
        let (b_tree_id, _) = b.document().ok_or(RepoError::NoDocument)?;
        let a_tree = read_tree_object(self.store(), a_tree_id)?;
        let b_tree = read_tree_object(self.store(), b_tree_id)?;
        let a_parts = keyed(&a_tree);
        let b_parts = keyed(&b_tree);
        let a_by_key: HashMap<&PartKey, (&[u8; 32], &PartEntry)> = a_parts
            .iter()
            .map(|p| (&p.key, (&p.digest, p.part)))
            .collect();
        let b_keys: HashSet<&PartKey> = b_parts.iter().map(|p| &p.key).collect();

        let a_meta = a.meta.as_ref();
        let b_meta = b.meta.as_ref();
        let mut summary = DiffSummary::default();
        for entry in &b_parts {
            let before = a_by_key.get(&entry.key);
            let differs = match before {
                None => true,
                Some((digest, _)) if *digest == &entry.digest => false,
                Some((_, earlier_part)) => {
                    !parts_effectively_equal(self.store(), self.daw(), earlier_part, entry.part)?
                }
            };
            if entry.key.track {
                match before {
                    None => summary.tracks_added.push(track_name(entry.part, b_meta)),
                    Some(_) if differs => {
                        summary.tracks_changed.push(track_name(entry.part, b_meta))
                    }
                    Some(_) => {}
                }
            } else if differs {
                summary.sections_changed.push(section_name(entry.part));
            }
        }
        for entry in &a_parts {
            if b_keys.contains(&entry.key) {
                continue;
            }
            if entry.key.track {
                summary.tracks_removed.push(track_name(entry.part, a_meta));
            } else {
                summary.sections_changed.push(section_name(entry.part));
            }
        }
        if let (Some(am), Some(bm)) = (a_meta, b_meta) {
            summary.scalars = scalars_for(am, bm, self.daw().version_label());
        }
        summary.samples_replaced = replaced_samples(&a.samples, &b.samples);
        Ok(summary)
    }

    /// Structured deep diff from save `a` to save `b`, applying [`Daw::blob_diff_digest`] to
    /// differing `Blob` leaves so untouched plugins with volatile state are omitted.
    pub fn deep_diff(&self, a: &Save, b: &Save) -> Result<DeepDiff, RepoError> {
        let (a_tree, _) = a.document().ok_or(RepoError::NoDocument)?;
        let (b_tree, _) = b.document().ok_or(RepoError::NoDocument)?;
        Ok(deep_diff_normalized(
            self.store(),
            self.daw(),
            *a_tree,
            a.meta.as_ref(),
            *b_tree,
            b.meta.as_ref(),
            replaced_samples(&a.samples, &b.samples),
        )?)
    }

    /// The clauses of the suggested message for the change from `a` to `b`: [`Repo::diff`] worded by
    /// [`summary_clauses_for_daw`] with each save's meta.
    pub fn clauses(&self, a: &Save, b: &Save) -> Result<Vec<Clause>, RepoError> {
        Ok(summary_clauses_for_daw(
            self.daw(),
            &self.diff(a, b)?,
            a.meta.as_ref(),
            b.meta.as_ref(),
        ))
    }

    /// Up to `limit` newest-first user commit messages on `branch` (skipping automatic checkpoints), used to
    /// give the LLM continuity and vocabulary from the song's history.
    pub fn recent_commit_messages(&self, set_id: &str, branch: &str, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(mut next) = self.read_ref(set_id, branch) else {
            return out;
        };
        while out.len() < limit {
            let Some(id) = next else {
                break;
            };
            let Ok(commit) = self.read_commit(&id) else {
                break;
            };
            if commit.kind == CommitKind::User && !commit.message.trim().is_empty() {
                out.push(commit.message);
            }
            next = commit.parent;
        }
        out
    }

    /// Rich diff from save `a` to save `b`, combining set metadata with per-part DAW inspection on changed
    /// tracks and sections.
    pub fn describe_diff(&self, a: &Save, b: &Save) -> Result<DetailedDiff, RepoError> {
        let (a_tree_id, _) = a.document().ok_or(RepoError::NoDocument)?;
        let (b_tree_id, _) = b.document().ok_or(RepoError::NoDocument)?;
        let a_tree = read_tree_object(self.store(), a_tree_id)?;
        let b_tree = read_tree_object(self.store(), b_tree_id)?;
        let a_parts = keyed(&a_tree);
        let b_parts = keyed(&b_tree);
        let a_by_key: HashMap<&PartKey, (&[u8; 32], &PartEntry)> = a_parts
            .iter()
            .map(|p| (&p.key, (&p.digest, p.part)))
            .collect();
        let b_keys: HashSet<&PartKey> = b_parts.iter().map(|p| &p.key).collect();

        let a_meta = a.meta.as_ref();
        let b_meta = b.meta.as_ref();
        let return_names: Vec<String> = b_meta
            .or(a_meta)
            .and_then(|m| m.structure.as_ref())
            .map(|s| {
                s.tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Return)
                    .map(|t| t.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut gap_bytes = Vec::new();
        for part in &b_tree.parts {
            if part.kind == PartKind::Gap {
                for leaf in &part.leaves {
                    if leaf.kind == LeafKind::Text {
                        let bytes = read_leaf(self.store(), &leaf.object)?;
                        gap_bytes.extend_from_slice(&bytes);
                    }
                }
            }
        }
        let part_ctx = PartDiffContext {
            return_names,
            locators: self.daw().extract_locators(&gap_bytes),
            beats_per_bar: crate::deep_diff::beats_per_bar_from_time_sig(
                b_meta.or(a_meta).and_then(|m| m.time_signature.as_deref()),
            ),
        };
        let a_positions = a_meta
            .and_then(|m| m.structure.as_ref())
            .map(|s| track_positions(&s.tracks));
        let b_positions = b_meta
            .and_then(|m| m.structure.as_ref())
            .map(|s| track_positions(&s.tracks));

        let mut out = DetailedDiff::default();
        if let (Some(am), Some(bm)) = (a_meta, b_meta) {
            out.scalars = scalars_for(am, bm, self.daw().version_label());
            if let (Some(was), Some(now)) = (
                am.structure.as_ref().and_then(|s| s.clips),
                bm.structure.as_ref().and_then(|s| s.clips),
            ) {
                let da = now.audio - was.audio;
                let dm = now.midi - was.midi;
                if da != 0 || dm != 0 {
                    out.clip_deltas = Some((da, dm));
                }
            }
            let was_samples: HashSet<&str> = am
                .sample_paths
                .iter()
                .flatten()
                .map(String::as_str)
                .collect();
            let now_samples: HashSet<&str> = bm
                .sample_paths
                .iter()
                .flatten()
                .map(String::as_str)
                .collect();
            for path in bm.sample_paths.iter().flatten() {
                if !was_samples.contains(path.as_str()) {
                    out.samples_added.push(file_name_only(path));
                }
            }
            for path in am.sample_paths.iter().flatten() {
                if !now_samples.contains(path.as_str()) {
                    out.samples_removed.push(file_name_only(path));
                }
            }
        }
        out.samples_replaced = replaced_samples(&a.samples, &b.samples);

        for entry in &b_parts {
            let before = a_by_key.get(&entry.key);
            let differs = match before {
                None => true,
                Some((digest, _)) if *digest == &entry.digest => false,
                Some((_, earlier_part)) => {
                    !parts_effectively_equal(self.store(), self.daw(), earlier_part, entry.part)?
                }
            };
            if entry.key.track {
                match before {
                    None => {
                        let found = find_track(entry.part, b_meta).map(|(_, t)| t);
                        out.tracks_added.push(TrackDetail {
                            name: track_name(entry.part, b_meta),
                            kind: found.map(|t| t.kind),
                            group: found.and_then(|t| group_name(t, b_meta)),
                            devices: found.map(|t| t.devices.clone()).unwrap_or_default(),
                        });
                    }
                    Some((_, earlier_part)) if differs => {
                        let earlier = find_track(earlier_part, a_meta);
                        let current = find_track(entry.part, b_meta);
                        let renamed_from = match (earlier, current) {
                            (Some((ai, et)), Some((bi, ct)))
                                if et.name != ct.name
                                    && !self.daw().is_track_renumber(
                                        et,
                                        a_positions
                                            .as_ref()
                                            .and_then(|p| p.get(ai).copied())
                                            .unwrap_or(0),
                                        ct,
                                        b_positions
                                            .as_ref()
                                            .and_then(|p| p.get(bi).copied())
                                            .unwrap_or(0),
                                    ) =>
                            {
                                Some(et.name.clone())
                            }
                            _ => None,
                        };
                        let mut devices_added = Vec::new();
                        let mut devices_removed = Vec::new();
                        if let (Some((_, et)), Some((_, ct))) = (earlier, current) {
                            let mut had = device_counts(&et.devices);
                            for device in &ct.devices {
                                if let Some(count) = had.get_mut(device.as_str())
                                    && *count > 0
                                {
                                    *count -= 1;
                                } else {
                                    devices_added.push(device.clone());
                                }
                            }
                            let mut has = device_counts(&ct.devices);
                            for device in &et.devices {
                                if let Some(count) = has.get_mut(device.as_str())
                                    && *count > 0
                                {
                                    *count -= 1;
                                } else {
                                    devices_removed.push(device.clone());
                                }
                            }
                        }
                        let (before_bytes, after_bytes) = part_diff_bytes_paired(
                            self.store(),
                            self.daw(),
                            earlier_part,
                            entry.part,
                        )?;
                        let part_diff = self.daw().describe_part_diff(
                            entry.part.tag.as_deref(),
                            &before_bytes,
                            &after_bytes,
                            &part_ctx,
                        );
                        out.tracks_changed.push(TrackChange {
                            name: track_name(entry.part, b_meta),
                            renamed_from,
                            kind: current.map(|(_, t)| t.kind),
                            group: current.and_then(|(_, t)| group_name(t, b_meta)),
                            existing_devices: current
                                .map(|(_, t)| t.devices.clone())
                                .unwrap_or_default(),
                            devices_added,
                            devices_removed,
                            details: part_diff.details,
                            blob_only_plugins: part_diff.blob_only_plugins,
                        });
                    }
                    Some(_) => {}
                }
            } else if differs {
                let part_diff = if let Some((_, earlier_part)) = before {
                    let (before_bytes, after_bytes) =
                        part_diff_bytes_paired(self.store(), self.daw(), earlier_part, entry.part)?;
                    self.daw().describe_part_diff(
                        entry.part.tag.as_deref(),
                        &before_bytes,
                        &after_bytes,
                        &part_ctx,
                    )
                } else {
                    PartDiff::default()
                };
                out.sections_changed.push(SectionChange {
                    tag: section_name(entry.part),
                    details: part_diff.details,
                    blob_only_plugins: part_diff.blob_only_plugins,
                });
            }
        }
        for entry in &a_parts {
            if b_keys.contains(&entry.key) {
                continue;
            }
            if entry.key.track {
                let found = find_track(entry.part, a_meta).map(|(_, t)| t);
                out.tracks_removed.push(TrackDetail {
                    name: track_name(entry.part, a_meta),
                    kind: found.map(|t| t.kind),
                    group: found.and_then(|t| group_name(t, a_meta)),
                    devices: found.map(|t| t.devices.clone()).unwrap_or_default(),
                });
            } else {
                out.sections_changed.push(SectionChange {
                    tag: section_name(entry.part),
                    details: Vec::new(),
                    blob_only_plugins: Vec::new(),
                });
            }
        }

        Ok(out)
    }
}
