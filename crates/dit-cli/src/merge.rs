//! `dit merge` and `dit rebase`: 3-way DAW document merging and commit rebasing with conflict
//! persistence, `--pick` resolution, `--continue`/`--abort`, and Live-open guards.

use std::collections::BTreeMap;
use std::path::Path;

use dit_core::{
    MergeReport, MergeResult, MergeState, RebaseResult, RebaseState, Repo, RepoError,
    TrackConflict, TrackPick,
};
use serde::Serialize;

use crate::commands::{
    CliError, WorkingFile, open, rel_path, resolve, resolve_set_and_branch, working_files,
};
use crate::context::Context;

/// Conflict payload serialized inline under `"status": "conflicts"` for `dit merge`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeConflictsOutput {
    pub set_id: String,
    pub target_branch: String,
    pub source_branch: String,
    pub base_commit: String,
    pub ours_commit: String,
    pub theirs_commit: String,
    pub conflicts: Vec<TrackConflict>,
    pub picks: BTreeMap<String, TrackPick>,
    pub report: MergeReport,
}

/// Structured `--json` result for `dit merge` / `--continue` / `--abort`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum MergeOutput {
    #[serde(rename_all = "camelCase")]
    UpToDate {
        set_id: String,
        target_branch: String,
        source_branch: String,
        head: String,
    },
    #[serde(rename_all = "camelCase")]
    FastForward {
        set_id: String,
        target_branch: String,
        source_branch: String,
        head: String,
    },
    #[serde(rename_all = "camelCase")]
    Merged {
        set_id: String,
        target_branch: String,
        source_branch: String,
        commit: String,
        report: MergeReport,
    },
    Conflicts(Box<MergeConflictsOutput>),
    #[serde(rename_all = "camelCase")]
    Aborted {
        set_id: String,
        target_branch: String,
        source_branch: String,
    },
}

/// Conflict payload serialized inline under `"status": "conflicts"` for `dit rebase`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RebaseConflictsOutput {
    pub set_id: String,
    pub target_branch: String,
    pub onto_branch: String,
    pub step: usize,
    pub total: usize,
    pub original_head: String,
    pub onto_commit: String,
    pub current_head: String,
    pub current_commit: String,
    pub replayed: Vec<String>,
    pub remaining: Vec<String>,
    pub conflicts: Vec<TrackConflict>,
    pub picks: BTreeMap<String, TrackPick>,
    pub report: MergeReport,
}

/// Structured `--json` result for `dit rebase` / `--continue` / `--abort`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum RebaseOutput {
    #[serde(rename_all = "camelCase")]
    UpToDate {
        set_id: String,
        target_branch: String,
        onto_branch: String,
        head: String,
    },
    #[serde(rename_all = "camelCase")]
    FastForward {
        set_id: String,
        target_branch: String,
        onto_branch: String,
        head: String,
    },
    #[serde(rename_all = "camelCase")]
    Rebased {
        set_id: String,
        target_branch: String,
        onto_branch: String,
        head: String,
        replayed: Vec<String>,
        total: usize,
    },
    Conflicts(Box<RebaseConflictsOutput>),
    #[serde(rename_all = "camelCase")]
    Aborted {
        set_id: String,
        target_branch: String,
        onto_branch: String,
        head: String,
    },
}

/// Parses `--pick <key>=ours|theirs` arguments into a conflict-key map.
pub fn parse_picks(raw: &[String]) -> Result<BTreeMap<String, TrackPick>, CliError> {
    let mut map = BTreeMap::new();
    for entry in raw {
        let Some((key, side)) = entry.rsplit_once('=') else {
            return Err(CliError(format!(
                "Invalid --pick value `{entry}`. Expected <key>=ours or <key>=theirs."
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(CliError(format!(
                "Invalid --pick value `{entry}`. Expected <key>=ours or <key>=theirs."
            )));
        }
        let pick = match side.trim().to_ascii_lowercase().as_str() {
            "ours" => TrackPick::Ours,
            "theirs" => TrackPick::Theirs,
            _ => {
                return Err(CliError(format!(
                    "Invalid --pick side `{side}` for `{key}`. Expected `ours` or `theirs`."
                )));
            }
        };
        map.insert(key.to_string(), pick);
    }
    Ok(map)
}

/// Starts a merge of `source_branch` into the target branch (`main` by default, or the branch
/// working file selected via `--set`). When `--pick` flags are passed up front and conflicts arise,
/// applies them immediately (continuing cleanly when every conflict is covered).
pub fn merge(
    cx: &mut Context,
    cwd: &Path,
    source_branch: &str,
    set: Option<&str>,
    raw_picks: &[String],
) -> Result<MergeOutput, CliError> {
    let picks = parse_picks(raw_picks)?;
    let repo = open(cx, cwd)?;
    let (set_id, target_branch, resolved_source) =
        resolve_merge_targets(cx, &repo, set, source_branch)?;
    let author = cx.author();
    let is_open = |path: &Path| cx.is_file_open(repo.daw(), path);

    let initial = repo
        .merge(&set_id, &target_branch, &resolved_source, &author, is_open)
        .map_err(|err| map_repo_error(&repo, err))?;

    match initial {
        MergeResult::Conflicts { state, report } if !picks.is_empty() => {
            apply_initial_merge_picks(&repo, *state, report, &picks, is_open)
        }
        other => Ok(merge_result_to_output(
            other,
            &set_id,
            &target_branch,
            &resolved_source,
        )),
    }
}

/// Continues an in-progress merge using persisted picks plus any `--pick` overrides.
pub fn merge_continue(
    cx: &Context,
    cwd: &Path,
    raw_picks: &[String],
) -> Result<MergeOutput, CliError> {
    let picks = parse_picks(raw_picks)?;
    let repo = open(cx, cwd)?;
    let prior = repo.merge_state()?;
    let picks_opt = (!picks.is_empty()).then_some(&picks);
    let result = repo
        .merge_continue(picks_opt, |path| cx.is_file_open(repo.daw(), path))
        .map_err(|err| map_repo_error(&repo, err))?;
    let (set_id, target_branch, source_branch) = prior
        .map(|s| (s.set_id, s.target_branch, s.source_branch))
        .unwrap_or_default();
    Ok(merge_result_to_output(
        result,
        &set_id,
        &target_branch,
        &source_branch,
    ))
}

/// Aborts an in-progress merge without touching the target working file or ref.
pub fn merge_abort(cx: &Context, cwd: &Path) -> Result<MergeOutput, CliError> {
    let repo = open(cx, cwd)?;
    let prior = repo.merge_state()?;
    repo.merge_abort(|path| cx.is_file_open(repo.daw(), path))
        .map_err(|err| map_repo_error(&repo, err))?;
    let (set_id, target_branch, source_branch) = prior
        .map(|s| (s.set_id, s.target_branch, s.source_branch))
        .unwrap_or_default();
    Ok(MergeOutput::Aborted {
        set_id,
        target_branch,
        source_branch,
    })
}

/// Starts a rebase of the target branch onto `onto_branch`. When `--pick` flags are passed up
/// front and the first conflicting commit arises, applies them immediately (continuing when every
/// conflict on that commit is covered).
pub fn rebase(
    cx: &mut Context,
    cwd: &Path,
    onto_branch: &str,
    set: Option<&str>,
    raw_picks: &[String],
) -> Result<RebaseOutput, CliError> {
    let picks = parse_picks(raw_picks)?;
    let repo = open(cx, cwd)?;
    let (set_id, target_branch, resolved_onto) =
        resolve_rebase_targets(cx, &repo, set, onto_branch)?;
    let author = cx.author();
    let is_open = |path: &Path| cx.is_file_open(repo.daw(), path);

    let initial = repo
        .rebase(&set_id, &target_branch, &resolved_onto, &author, is_open)
        .map_err(|err| map_repo_error(&repo, err))?;

    match initial {
        RebaseResult::Conflicts { state, report } if !picks.is_empty() => {
            apply_initial_rebase_picks(&repo, *state, report, &picks, is_open)
        }
        other => Ok(rebase_result_to_output(
            other,
            &set_id,
            &target_branch,
            &resolved_onto,
        )),
    }
}

/// Continues an in-progress rebase using persisted picks plus any `--pick` overrides.
pub fn rebase_continue(
    cx: &Context,
    cwd: &Path,
    raw_picks: &[String],
) -> Result<RebaseOutput, CliError> {
    let picks = parse_picks(raw_picks)?;
    let repo = open(cx, cwd)?;
    let prior = repo.rebase_state()?;
    let picks_opt = (!picks.is_empty()).then_some(&picks);
    let result = repo
        .rebase_continue(picks_opt, |path| cx.is_file_open(repo.daw(), path))
        .map_err(|err| map_repo_error(&repo, err))?;
    let (set_id, target_branch, onto_branch) = prior
        .map(|s| (s.set_id, s.target_branch, s.onto_branch))
        .unwrap_or_default();
    Ok(rebase_result_to_output(
        result,
        &set_id,
        &target_branch,
        &onto_branch,
    ))
}

/// Aborts an in-progress rebase and restores the target branch ref, save log, and working file.
pub fn rebase_abort(cx: &Context, cwd: &Path) -> Result<RebaseOutput, CliError> {
    let repo = open(cx, cwd)?;
    let prior = repo.rebase_state()?;
    let head = repo
        .rebase_abort(|path| cx.is_file_open(repo.daw(), path))
        .map_err(|err| map_repo_error(&repo, err))?;
    let (set_id, target_branch, onto_branch) = prior
        .map(|s| (s.set_id, s.target_branch, s.onto_branch))
        .unwrap_or_default();
    Ok(RebaseOutput::Aborted {
        set_id,
        target_branch,
        onto_branch,
        head: head.to_string(),
    })
}

fn apply_initial_merge_picks(
    repo: &Repo,
    mut state: MergeState,
    report: MergeReport,
    picks: &BTreeMap<String, TrackPick>,
    is_open: impl Fn(&Path) -> bool,
) -> Result<MergeOutput, CliError> {
    for key in picks.keys() {
        if !state.conflicts.iter().any(|c| c.key == *key) {
            let _ = repo.merge_abort(&is_open);
            return Err(RepoError::UnknownConflictKey(key.clone()).into());
        }
    }
    let all_covered = state.conflicts.iter().all(|c| picks.contains_key(&c.key));
    if all_covered {
        let set_id = state.set_id.clone();
        let target_branch = state.target_branch.clone();
        let source_branch = state.source_branch.clone();
        let result = repo
            .merge_continue(Some(picks), is_open)
            .map_err(|err| map_repo_error(repo, err))?;
        return Ok(merge_result_to_output(
            result,
            &set_id,
            &target_branch,
            &source_branch,
        ));
    }
    for (key, pick) in picks {
        state = repo
            .merge_pick(key, *pick)
            .map_err(|err| map_repo_error(repo, err))?;
    }
    Ok(merge_conflicts_output(state, report))
}

fn apply_initial_rebase_picks(
    repo: &Repo,
    mut state: RebaseState,
    report: MergeReport,
    picks: &BTreeMap<String, TrackPick>,
    is_open: impl Fn(&Path) -> bool,
) -> Result<RebaseOutput, CliError> {
    for key in picks.keys() {
        if !state.conflicts.iter().any(|c| c.key == *key) {
            let _ = repo.rebase_abort(&is_open);
            return Err(RepoError::UnknownConflictKey(key.clone()).into());
        }
    }
    let all_covered = state.conflicts.iter().all(|c| picks.contains_key(&c.key));
    if all_covered {
        let set_id = state.set_id.clone();
        let target_branch = state.target_branch.clone();
        let onto_branch = state.onto_branch.clone();
        let result = repo
            .rebase_continue(Some(picks), is_open)
            .map_err(|err| map_repo_error(repo, err))?;
        return Ok(rebase_result_to_output(
            result,
            &set_id,
            &target_branch,
            &onto_branch,
        ));
    }
    for (key, pick) in picks {
        state = repo
            .rebase_pick(key, *pick)
            .map_err(|err| map_repo_error(repo, err))?;
    }
    Ok(rebase_conflicts_output(state, report))
}

fn merge_result_to_output(
    result: MergeResult,
    set_id: &str,
    target_branch: &str,
    source_branch: &str,
) -> MergeOutput {
    match result {
        MergeResult::UpToDate { head } => MergeOutput::UpToDate {
            set_id: set_id.to_string(),
            target_branch: target_branch.to_string(),
            source_branch: source_branch.to_string(),
            head: head.to_string(),
        },
        MergeResult::FastForward { head } => MergeOutput::FastForward {
            set_id: set_id.to_string(),
            target_branch: target_branch.to_string(),
            source_branch: source_branch.to_string(),
            head: head.to_string(),
        },
        MergeResult::Merged { commit, report } => MergeOutput::Merged {
            set_id: set_id.to_string(),
            target_branch: target_branch.to_string(),
            source_branch: source_branch.to_string(),
            commit: commit.to_string(),
            report,
        },
        MergeResult::Conflicts { state, report } => merge_conflicts_output(*state, report),
    }
}

fn merge_conflicts_output(state: MergeState, report: MergeReport) -> MergeOutput {
    MergeOutput::Conflicts(Box::new(MergeConflictsOutput {
        set_id: state.set_id,
        target_branch: state.target_branch,
        source_branch: state.source_branch,
        base_commit: state.base_commit.to_string(),
        ours_commit: state.ours_commit.to_string(),
        theirs_commit: state.theirs_commit.to_string(),
        conflicts: state.conflicts,
        picks: state.picks,
        report,
    }))
}

fn rebase_result_to_output(
    result: RebaseResult,
    set_id: &str,
    target_branch: &str,
    onto_branch: &str,
) -> RebaseOutput {
    match result {
        RebaseResult::UpToDate { head } => RebaseOutput::UpToDate {
            set_id: set_id.to_string(),
            target_branch: target_branch.to_string(),
            onto_branch: onto_branch.to_string(),
            head: head.to_string(),
        },
        RebaseResult::FastForward { head } => RebaseOutput::FastForward {
            set_id: set_id.to_string(),
            target_branch: target_branch.to_string(),
            onto_branch: onto_branch.to_string(),
            head: head.to_string(),
        },
        RebaseResult::Rebased { head, replayed } => {
            let total = replayed.len();
            RebaseOutput::Rebased {
                set_id: set_id.to_string(),
                target_branch: target_branch.to_string(),
                onto_branch: onto_branch.to_string(),
                head: head.to_string(),
                replayed: replayed.into_iter().map(|id| id.to_string()).collect(),
                total,
            }
        }
        RebaseResult::Conflicts { state, report } => rebase_conflicts_output(*state, report),
    }
}

fn rebase_conflicts_output(state: RebaseState, report: MergeReport) -> RebaseOutput {
    let step = state.replayed_commits.len() + 1;
    let total = state.replayed_commits.len() + 1 + state.remaining_commits.len();
    RebaseOutput::Conflicts(Box::new(RebaseConflictsOutput {
        set_id: state.set_id,
        target_branch: state.target_branch,
        onto_branch: state.onto_branch,
        step,
        total,
        original_head: state.original_head.to_string(),
        onto_commit: state.onto_commit.to_string(),
        current_head: state.current_head.to_string(),
        current_commit: state.current_commit.to_string(),
        replayed: state
            .replayed_commits
            .into_iter()
            .map(|id| id.to_string())
            .collect(),
        remaining: state
            .remaining_commits
            .into_iter()
            .map(|id| id.to_string())
            .collect(),
        conflicts: state.conflicts,
        picks: state.picks,
        report,
    }))
}

/// Resolves `(set_id, target_branch, source_branch)` for `dit merge <source> [--set <set>]`.
///
/// - When `--set` is passed, the named working file determines both the set and the target branch
///   (e.g. `Song.als` -> `main`, `Song @alt.als` -> `alt`).
/// - Otherwise, `<source>` locates the set; when `<source>` is not `main`, the target defaults to
///   `main`; when `<source>` is `main`, the target is the set's other branch (most recently saved
///   if multiple non-`main` branches exist).
fn resolve_merge_targets(
    cx: &mut Context,
    repo: &Repo,
    set: Option<&str>,
    source_branch: &str,
) -> Result<(String, String, String), CliError> {
    if let Some(set_name) = set {
        let wf = resolve(&working_files(repo)?, set_name)?;
        let stored_source = resolve_branch_on_set(repo, &wf.set_id, source_branch)?;
        return Ok((wf.set_id, wf.branch, stored_source));
    }

    let (set_id, stored_source) = resolve_set_and_branch(cx, repo, None, source_branch)?;
    let target_branch = if !stored_source.eq_ignore_ascii_case("main") {
        "main".to_string()
    } else {
        pick_other_branch(repo, &set_id, &stored_source)?
    };
    Ok((set_id, target_branch, stored_source))
}

/// Resolves `(set_id, target_branch, onto_branch)` for `dit rebase <onto> [--set <set>]`.
///
/// - When `--set` is passed, the named working file determines both the set and the target branch
///   being rebased (e.g. `Song @feat.als` -> rebases `feat` onto `<onto>`).
/// - Otherwise, `<onto>` locates the set and the target branch is the set's other branch (most
///   recently saved if multiple branches exist besides `<onto>`).
fn resolve_rebase_targets(
    cx: &mut Context,
    repo: &Repo,
    set: Option<&str>,
    onto_branch: &str,
) -> Result<(String, String, String), CliError> {
    if let Some(set_name) = set {
        let wf = resolve(&working_files(repo)?, set_name)?;
        let stored_onto = resolve_branch_on_set(repo, &wf.set_id, onto_branch)?;
        return Ok((wf.set_id, wf.branch, stored_onto));
    }

    let (set_id, stored_onto) = resolve_set_and_branch(cx, repo, None, onto_branch)?;
    let target_branch = pick_other_branch(repo, &set_id, &stored_onto)?;
    Ok((set_id, target_branch, stored_onto))
}

fn resolve_branch_on_set(repo: &Repo, set_id: &str, branch: &str) -> Result<String, CliError> {
    if branch.eq_ignore_ascii_case("main") {
        return Ok("main".to_string());
    }
    let branches = repo.branch_files(set_id)?;
    if branches.contains_key(branch) {
        return Ok(branch.to_string());
    }
    let folded = branch.to_lowercase();
    branches
        .keys()
        .find(|key| key.to_lowercase() == folded)
        .cloned()
        .ok_or_else(|| RepoError::BranchNotFound(branch.to_string()).into())
}

/// Picks the target branch on `set_id` excluding `excluded_branch`. Returns `excluded_branch`
/// itself when no other branch exists so `dit-core` reports `RepoError::SameBranch`.
fn pick_other_branch(repo: &Repo, set_id: &str, excluded_branch: &str) -> Result<String, CliError> {
    let mut others: Vec<WorkingFile> = working_files(repo)?
        .into_iter()
        .filter(|wf| wf.set_id == set_id && !wf.branch.eq_ignore_ascii_case(excluded_branch))
        .collect();
    if others.is_empty() {
        return Ok(excluded_branch.to_string());
    }
    if others.len() == 1 {
        return Ok(others.remove(0).branch);
    }

    let mut newest: Option<(i64, String)> = None;
    for wf in &others {
        if let Some(id) = repo.log(&wf.set_id, &wf.branch)?.pop() {
            let save = repo.read_save(&id)?;
            if newest
                .as_ref()
                .is_none_or(|(at, _)| save.file_updated_at >= *at)
            {
                newest = Some((save.file_updated_at, wf.branch.clone()));
            }
        }
    }
    if let Some((_, branch)) = newest {
        return Ok(branch);
    }
    // Fall back to the first non-main branch (deterministic by sorted file order) when none have
    // local saves yet (e.g. freshly created branches with commits inherited from main).
    if let Some(non_main) = others.iter().find(|wf| wf.branch != "main") {
        return Ok(non_main.branch.clone());
    }
    Ok(others.remove(0).branch)
}

fn map_repo_error(repo: &Repo, error: RepoError) -> CliError {
    match error {
        RepoError::FileOpenInDaw { path } => {
            let daw = repo.daw().display_name();
            CliError(format!(
                "{} is currently open in {daw}. Close it in {daw} before merging or rebasing.",
                rel_path(repo.root(), &path),
            ))
        }
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dit_core::{DeepChangeStatus, DeepTrackDiff, TrackKind, TrackSideSummary};
    use serde_json::Value;

    #[test]
    fn parse_picks_accepts_ours_and_theirs_case_insensitively() {
        let picks = parse_picks(&[
            "track:AudioTrack:1=ours".to_string(),
            "section:MasterTrack=THEIRS".to_string(),
            "track:MidiTrack:4=Ours".to_string(),
        ])
        .unwrap();
        assert_eq!(picks.get("track:AudioTrack:1"), Some(&TrackPick::Ours));
        assert_eq!(picks.get("section:MasterTrack"), Some(&TrackPick::Theirs));
        assert_eq!(picks.get("track:MidiTrack:4"), Some(&TrackPick::Ours));
    }

    #[test]
    fn parse_picks_rejects_malformed_entries() {
        for bad in [
            "track:AudioTrack:1",
            "=ours",
            "  =theirs",
            "track:AudioTrack:1=both",
            "track:AudioTrack:1=",
        ] {
            let err = parse_picks(&[bad.to_string()]).unwrap_err();
            assert!(
                err.to_string().contains("--pick"),
                "unexpected error for `{bad}`: {err}"
            );
        }
    }

    fn sample_conflict() -> TrackConflict {
        TrackConflict {
            key: "track:AudioTrack:1".to_string(),
            track_id: Some(1),
            name: "Bass".to_string(),
            kind: "audio".to_string(),
            ours: TrackSideSummary {
                name: "Bass".to_string(),
                kind: "audio".to_string(),
                devices: vec!["EQ Eight".to_string()],
                color: Some("#ff0000".to_string()),
                deleted: false,
            },
            theirs: TrackSideSummary {
                name: "Bass".to_string(),
                kind: "audio".to_string(),
                devices: vec!["Compressor".to_string()],
                color: None,
                deleted: false,
            },
            ours_diff: Some(DeepTrackDiff {
                id: Some(1),
                name: "Bass".to_string(),
                previous_name: None,
                kind: TrackKind::Audio,
                status: DeepChangeStatus::Changed,
                group_path: Vec::new(),
                mixer: None,
                routing: None,
                frozen: None,
                devices: Vec::new(),
                clips: Vec::new(),
                automation: Vec::new(),
            }),
            theirs_diff: None,
        }
    }

    fn empty_report() -> MergeReport {
        MergeReport {
            tracks_added_from_theirs: Vec::new(),
            tracks_taken_from_theirs: Vec::new(),
            tracks_removed_from_theirs: Vec::new(),
            tracks_kept_from_ours: Vec::new(),
            conflicts: Vec::new(),
        }
    }

    #[test]
    fn merge_output_serializes_kebab_status_and_camel_case_fields() {
        let up_to_date: Value = serde_json::to_value(MergeOutput::UpToDate {
            set_id: "s1".into(),
            target_branch: "main".into(),
            source_branch: "feat".into(),
            head: "abcd".into(),
        })
        .unwrap();
        assert_eq!(up_to_date["status"], "up-to-date");
        assert_eq!(up_to_date["setId"], "s1");
        assert_eq!(up_to_date["targetBranch"], "main");
        assert_eq!(up_to_date["sourceBranch"], "feat");

        let ff: Value = serde_json::to_value(MergeOutput::FastForward {
            set_id: "s1".into(),
            target_branch: "main".into(),
            source_branch: "feat".into(),
            head: "abcd".into(),
        })
        .unwrap();
        assert_eq!(ff["status"], "fast-forward");

        let merged: Value = serde_json::to_value(MergeOutput::Merged {
            set_id: "s1".into(),
            target_branch: "main".into(),
            source_branch: "feat".into(),
            commit: "ef01".into(),
            report: empty_report(),
        })
        .unwrap();
        assert_eq!(merged["status"], "merged");
        assert_eq!(merged["commit"], "ef01");
        assert!(merged["report"]["tracksAddedFromTheirs"].is_array());

        let conflicts: Value =
            serde_json::to_value(MergeOutput::Conflicts(Box::new(MergeConflictsOutput {
                set_id: "s1".into(),
                target_branch: "main".into(),
                source_branch: "feat".into(),
                base_commit: "b0".into(),
                ours_commit: "o0".into(),
                theirs_commit: "t0".into(),
                conflicts: vec![sample_conflict()],
                picks: BTreeMap::new(),
                report: empty_report(),
            })))
            .unwrap();
        assert_eq!(conflicts["status"], "conflicts");
        assert_eq!(conflicts["baseCommit"], "b0");
        assert_eq!(conflicts["oursCommit"], "o0");
        assert_eq!(conflicts["theirsCommit"], "t0");
        assert_eq!(conflicts["conflicts"][0]["key"], "track:AudioTrack:1");
        assert_eq!(conflicts["conflicts"][0]["trackId"], 1);
        assert_eq!(conflicts["conflicts"][0]["name"], "Bass");
        assert_eq!(conflicts["conflicts"][0]["kind"], "audio");
        assert!(conflicts["conflicts"][0]["ours"].is_object());
        assert!(conflicts["conflicts"][0]["theirs"].is_object());
        assert!(conflicts["conflicts"][0]["oursDiff"].is_object());

        let aborted: Value = serde_json::to_value(MergeOutput::Aborted {
            set_id: "s1".into(),
            target_branch: "main".into(),
            source_branch: "feat".into(),
        })
        .unwrap();
        assert_eq!(aborted["status"], "aborted");
        assert_eq!(aborted["targetBranch"], "main");
    }

    #[test]
    fn rebase_output_serializes_kebab_status_and_step_total() {
        let rebased: Value = serde_json::to_value(RebaseOutput::Rebased {
            set_id: "s1".into(),
            target_branch: "feat".into(),
            onto_branch: "main".into(),
            head: "c2".into(),
            replayed: vec!["c1".into(), "c2".into()],
            total: 2,
        })
        .unwrap();
        assert_eq!(rebased["status"], "rebased");
        assert_eq!(rebased["ontoBranch"], "main");
        assert_eq!(rebased["total"], 2);
        assert_eq!(rebased["replayed"].as_array().unwrap().len(), 2);

        let conflicts: Value =
            serde_json::to_value(RebaseOutput::Conflicts(Box::new(RebaseConflictsOutput {
                set_id: "s1".into(),
                target_branch: "feat".into(),
                onto_branch: "main".into(),
                step: 2,
                total: 3,
                original_head: "orig".into(),
                onto_commit: "onto".into(),
                current_head: "cur_h".into(),
                current_commit: "cur_c".into(),
                replayed: vec!["r1".into()],
                remaining: vec!["rem3".into()],
                conflicts: vec![sample_conflict()],
                picks: BTreeMap::new(),
                report: empty_report(),
            })))
            .unwrap();
        assert_eq!(conflicts["status"], "conflicts");
        assert_eq!(conflicts["step"], 2);
        assert_eq!(conflicts["total"], 3);
        assert_eq!(conflicts["originalHead"], "orig");
        assert_eq!(conflicts["currentCommit"], "cur_c");

        let aborted: Value = serde_json::to_value(RebaseOutput::Aborted {
            set_id: "s1".into(),
            target_branch: "feat".into(),
            onto_branch: "main".into(),
            head: "orig".into(),
        })
        .unwrap();
        assert_eq!(aborted["status"], "aborted");
        assert_eq!(aborted["head"], "orig");
    }
}
