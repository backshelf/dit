//! `dit clone`, `dit fetch`, and `dit pull` over `dit_core::remote::{clone, fetch, pull}`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dit_core::remote::{
    self, CloneReport, FetchReport, Instance, PullOptions, PullReport, RemoteBackend, SyncError,
    SyncProgress,
};
use dit_core::{RemoteTarget, RepoList};
use dit_daws::registry;
use serde::Serialize;

use crate::commands::{CliError, open, resolve, working_files};
use crate::context::Context;

impl From<SyncError> for CliError {
    fn from(error: SyncError) -> Self {
        CliError(error.to_string())
    }
}

/// Parsed target of `dit clone <url-or-id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneTarget {
    pub instance: Option<Instance>,
    pub repo_id: i64,
}

/// Parses a hub repo reference: either a positive numeric repo id (`42`) or an instance URL
/// naming the repo (`/repos/42`, `/api/dit/v1/repos/42`, `/api/repos/42`, `/project/1/repos/42`, `/projects/1/repo/42`).
pub fn parse_clone_target(raw: &str) -> Result<CloneTarget, CliError> {
    let trimmed = raw.trim();
    if let Some(id) = parse_positive_id(trimmed) {
        return Ok(CloneTarget {
            instance: None,
            repo_id: id,
        });
    }

    let invalid = || {
        CliError(format!(
            "Could not parse hub repo from `{trimmed}`. Pass a repo URL (e.g. https://<host>/repos/<id>) or numeric repo id."
        ))
    };

    let (scheme, rest) = trimmed.split_once("://").ok_or_else(invalid)?;
    let rest = rest.split_once('#').map_or(rest, |(before, _)| before);
    let rest = rest.split_once('?').map_or(rest, |(before, _)| before);
    let (authority, path) = rest.split_once('/').ok_or_else(invalid)?;
    let instance = Instance::parse(&format!("{scheme}://{authority}")).map_err(|_| invalid())?;
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    let id_str = match segments.as_slice() {
        ["api", "dit", "v1", "repos", id] | ["api", "repos", id] | ["repos", id] | ["repo", id] => {
            *id
        }
        ["project", _, "repos", id]
        | ["project", _, "repo", id]
        | ["projects", _, "repos", id]
        | ["projects", _, "repo", id] => *id,
        _ => return Err(invalid()),
    };
    let repo_id = parse_positive_id(id_str).ok_or_else(invalid)?;
    Ok(CloneTarget {
        instance: Some(instance),
        repo_id,
    })
}

fn parse_positive_id(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok().filter(|id| *id > 0)
}

fn resolve_folder_clone_path(cwd: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return None;
    }
    let path = Path::new(trimmed);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if candidate.join("dit-remote.toml").is_file() {
        return Some(candidate);
    }
    // Treat explicit filesystem paths (absolute, relative with separator, or existing dir)
    // as folder remotes rather than HTTP hub URLs, while letting bare numeric IDs fall through.
    if parse_positive_id(trimmed).is_none()
        && (candidate.is_dir()
            || path.is_absolute()
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
            || trimmed.starts_with(".\\")
            || trimmed.starts_with("..\\")
            || trimmed.contains('/')
            || trimmed.contains('\\'))
    {
        return Some(candidate);
    }
    None
}

fn resolve_clone_daw<'a>(
    registry: &'a dit_core::Registry,
    daw_id: Option<&str>,
    mut rel_paths: impl Iterator<Item = &'a str>,
) -> Result<&'static dyn dit_core::Daw, CliError> {
    match daw_id {
        Some(id) => registry
            .by_id(id)
            .ok_or_else(|| CliError(format!("Unsupported DAW '{id}' for this repository."))),
        None => rel_paths
            .find_map(|rel| {
                let ext = Path::new(rel).extension()?.to_str()?;
                registry.all().iter().copied().find(|d| {
                    d.set_extensions()
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(ext))
                })
            })
            .or_else(|| registry.all().first().copied())
            .ok_or_else(|| CliError("No DAW modules registered.".to_string())),
    }
}

/// Clones a hub repo or bare folder remote into `dir` (or `<RepoName> Project` inside `cwd` when `dir` is omitted).
pub fn clone(
    cx: &mut Context,
    cwd: &Path,
    url_or_id: &str,
    dir: Option<&Path>,
) -> Result<CloneReport, CliError> {
    if let Some(folder_path) = resolve_folder_clone_path(cwd, url_or_id) {
        let folder = crate::remote::open_folder_remote(cx, &folder_path)
            .map_err(|e| CliError(e.to_string()))?;
        let remote_repo = folder.inspect().map_err(|e| CliError(e.to_string()))?;
        let destination: PathBuf = match dir {
            Some(path) if path.is_absolute() => path.to_path_buf(),
            Some(path) => cwd.join(path),
            None => remote::default_clone_dir(cwd, &remote_repo.name),
        };
        let reg = registry();
        let daw = resolve_clone_daw(
            &reg,
            remote_repo.daw.as_deref(),
            remote_repo
                .sets
                .iter()
                .filter_map(|s| s.relative_path.as_deref()),
        )?;
        let mut last = None;
        let report = remote::clone_from(&folder, &destination, daw, &mut |step| {
            emit_progress(cx, &mut last, step, "Writing files…");
        })?;
        if let Ok(config) = cx.remote.config_path() {
            let _ = RepoList::update(&config.with_file_name("repos.toml"), |list| {
                list.add(&report.path)
            });
        }
        return Ok(report);
    }

    let target = parse_clone_target(url_or_id)?;
    let remote = cx.remote.open().map_err(|e| CliError(e.to_string()))?;
    if let Some(expected) = &target.instance
        && expected != remote.client().instance()
    {
        return Err(CliError(format!(
            "That repo is on {}; dit is signed in to {}. Run dit login {}.",
            expected.url(),
            remote.client().instance().url(),
            expected.url()
        )));
    }

    let hub_repo =
        remote::get_repo(&remote, target.repo_id).map_err(|e| CliError(e.to_string()))?;
    let destination: PathBuf = match dir {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => cwd.join(path),
        None => remote::default_clone_dir(cwd, &hub_repo.name),
    };

    let reg = registry();
    let daw = resolve_clone_daw(
        &reg,
        hub_repo.daw.as_deref(),
        hub_repo
            .sets
            .iter()
            .filter_map(|s| s.relative_path.as_deref()),
    )?;

    let mut last = None;
    let report = remote::clone(&remote, target.repo_id, &destination, daw, &mut |step| {
        emit_progress(cx, &mut last, step, "Writing files…");
    })?;

    // Register the cloned repo in `repos.toml` so the dit app tracks it (best-effort).
    if let Ok(config) = cx.remote.config_path() {
        let _ = RepoList::update(&config.with_file_name("repos.toml"), |list| {
            list.add(&report.path)
        });
    }

    Ok(report)
}

/// Wrapper around [`FetchReport`] carrying main file names for human-readable output.
#[derive(Serialize)]
pub struct FetchResult {
    #[serde(flatten)]
    pub report: FetchReport,
    #[serde(skip)]
    pub files: BTreeMap<String, String>,
}

/// Fetches remote refs and missing objects from the repo's remote without touching working files.
pub fn fetch(cx: &mut Context, cwd: &Path, set: Option<&str>) -> Result<FetchResult, CliError> {
    let repo = open(cx, cwd)?;
    let set_id = match set {
        Some(name) => Some(resolve(&working_files(&repo)?, name)?.set_id),
        None => None,
    };
    let report = if let Some(RemoteTarget::Folder(path)) = repo.remote_target()? {
        let folder =
            crate::remote::open_folder_remote(cx, &path).map_err(|e| CliError(e.to_string()))?;
        let mut last = None;
        remote::fetch_from(&repo, &folder, set_id.as_deref(), &mut |step| {
            emit_progress(cx, &mut last, step, "Writing objects…");
        })?
    } else {
        let remote = cx.remote.open().map_err(|e| CliError(e.to_string()))?;
        let mut last = None;
        remote::fetch(&repo, &remote, set_id.as_deref(), &mut |step| {
            emit_progress(cx, &mut last, step, "Writing objects…");
        })?
    };
    let files = repo.sets()?;
    Ok(FetchResult { report, files })
}

/// Wrapper around [`PullReport`] carrying repo root and file names for human-readable output.
#[derive(Serialize)]
pub struct PullResult {
    #[serde(flatten)]
    pub report: PullReport,
    #[serde(skip)]
    pub root: PathBuf,
    #[serde(skip)]
    pub files: BTreeMap<String, String>,
}

/// Fetches updates and applies them safely: clean, closed branches fast-forward in place,
/// while open or modified branches preserve local work and write `@hub-<date>.als`.
pub fn pull(
    cx: &mut Context,
    cwd: &Path,
    set: Option<&str>,
    branch: Option<&str>,
) -> Result<PullResult, CliError> {
    let repo = open(cx, cwd)?;
    let set_id = match set {
        Some(name) => Some(resolve(&working_files(&repo)?, name)?.set_id),
        None => None,
    };
    let options = PullOptions {
        set: set_id,
        branch: branch.map(str::to_string),
        date_override: None,
    };

    // Snapshot open-set detection once up front (honoring `cx.is_open`, `cx.open_set_path`, and
    // `daw.log_open_set`) so the progress callback can borrow `cx` mutably without aliasing.
    let is_open_override = cx.is_open;
    let open_path = if is_open_override.is_none() {
        cx.open_set_path
            .and_then(|get_open| get_open())
            .or_else(|| {
                crate::context::home_dir()
                    .and_then(|home| repo.daw().log_open_set(&home).ok())
                    .filter(|state| state.running)
                    .and_then(|state| state.set)
            })
    } else {
        None
    };

    let check_open = |path: &Path| {
        if let Some(check) = is_open_override {
            check(path)
        } else {
            open_path
                .as_deref()
                .is_some_and(|open| crate::context::paths_match(open, path))
        }
    };

    let report = if let Some(RemoteTarget::Folder(path)) = repo.remote_target()? {
        let folder =
            crate::remote::open_folder_remote(cx, &path).map_err(|e| CliError(e.to_string()))?;
        let mut last = None;
        remote::pull_from(&repo, &folder, &options, check_open, &mut |step| {
            emit_progress(cx, &mut last, step, "Updating files…");
        })?
    } else {
        let remote = cx.remote.open().map_err(|e| CliError(e.to_string()))?;
        let mut last = None;
        remote::pull(&repo, &remote, &options, check_open, &mut |step| {
            emit_progress(cx, &mut last, step, "Updating files…");
        })?
    };
    let files = repo.sets()?;
    Ok(PullResult {
        report,
        root: repo.root().to_path_buf(),
        files,
    })
}

fn emit_progress(
    cx: &mut Context,
    last: &mut Option<SyncProgress>,
    step: SyncProgress,
    writing_msg: &str,
) {
    let line = match step {
        SyncProgress::Fetching { .. } if last.is_none() => Some("Fetching from the hub…"),
        SyncProgress::Writing => Some(writing_msg),
        SyncProgress::Fetching { .. } => None,
    };
    *last = Some(step);
    if let Some(line) = line {
        cx.say(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numeric_repo_ids_and_hub_urls() {
        let bare = parse_clone_target("42").unwrap();
        assert_eq!(bare.instance, None);
        assert_eq!(bare.repo_id, 42);

        for url in [
            "https://hub.example.com/repos/7",
            "https://hub.example.com/repos/7/",
            "https://hub.example.com/api/repos/7",
            "https://hub.example.com/project/3/repos/7",
            "https://hub.example.com/project/3/repo/7?tab=sets#top",
            "https://hub.example.com/projects/3/repos/7",
            "http://127.0.0.1:8080/repos/7",
        ] {
            let parsed = parse_clone_target(url).unwrap();
            assert_eq!(parsed.repo_id, 7, "{url}");
            assert!(parsed.instance.is_some(), "{url}");
        }
    }

    #[test]
    fn rejects_invalid_clone_targets() {
        for raw in [
            "",
            "0",
            "-5",
            "not-a-url",
            "https://hub.example.com/",
            "https://hub.example.com/repos/abc",
            "https://hub.example.com/tracks/7",
        ] {
            assert!(parse_clone_target(raw).is_err(), "{raw:?}");
        }
    }
}
