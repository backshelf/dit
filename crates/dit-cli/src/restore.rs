//! `restore` over `dit_core::remote::{restore, restore_from}`.

use std::path::{Path, PathBuf};

use dit_core::remote::{self, CommitSelector, Progress, Restored};
use dit_core::{RemoteTarget, RepoList};
use dit_daws::registry;

use crate::commands::CliError;
use crate::context::Context;

impl From<remote::RestoreError> for CliError {
    fn from(error: remote::RestoreError) -> Self {
        CliError(error.to_string())
    }
}

/// The repos a restore looks through for the one the commit belongs to: the one `cwd` is in, when it is in one, then
/// those the dit app tracks (`repos.toml`, beside the user config).
fn candidates(cx: &Context, cwd: &Path) -> Vec<PathBuf> {
    let mut repos: Vec<PathBuf> = dit_core::Repo::open(cwd, &registry())
        .map(|repo| repo.root().to_path_buf())
        .into_iter()
        .collect();
    if let Ok(config) = cx.remote.config_path()
        && let Ok(list) = RepoList::load(&config.with_file_name("repos.toml"))
    {
        for repo in list.repos {
            if !repos.contains(&repo) {
                repos.push(repo);
            }
        }
    }
    repos
}

/// Restores a commit from the repo's remote (by hash prefix for a folder remote, or by numeric
/// commit id for an HTTP hub) as a new branch `name`.
pub fn restore(
    cx: &mut Context,
    cwd: &Path,
    commit: &str,
    name: Option<&str>,
) -> Result<Restored, CliError> {
    let reg = registry();
    let repos = candidates(cx, cwd);
    if let Ok(repo) = dit_core::Repo::open(cwd, &reg)
        && let Ok(Some(RemoteTarget::Folder(path))) = repo.remote_target()
    {
        let folder =
            crate::remote::open_folder_remote(cx, &path).map_err(|e| CliError(e.to_string()))?;
        let mut last = None;
        let restored = remote::restore_from(
            &repos,
            &reg,
            &folder,
            &CommitSelector::HashPrefix(commit.to_string()),
            name,
            &mut |step| {
                let line = match step {
                    Progress::Fetching { .. } if last.is_none() => Some("Fetching from remote…"),
                    Progress::Writing => Some("Writing the file…"),
                    Progress::Fetching { .. } => None,
                };
                last = Some(step);
                if let Some(line) = line {
                    cx.say(line);
                }
            },
        )?;
        return Ok(restored);
    }

    let commit_id: i64 = commit.parse().map_err(|_| {
        CliError(format!(
            "`{commit}` is not a numeric commit id. Pass a numeric id for an HTTP remote, or bind a folder remote with `dit remote add <path>` to restore by commit hash."
        ))
    })?;
    let hub = cx
        .remote
        .open()
        .map_err(|error| CliError(error.to_string()))?;
    let mut last = None;
    let restored = remote::restore(&repos, &reg, &hub, commit_id, name, &mut |step| {
        // One line when the fetching starts and one when the file is written: a progress bar's two ends.
        let line = match step {
            Progress::Fetching { .. } if last.is_none() => Some("Fetching from the hub…"),
            Progress::Writing => Some("Writing the file…"),
            Progress::Fetching { .. } => None,
        };
        last = Some(step);
        if let Some(line) = line {
            cx.say(line);
        }
    })?;
    Ok(restored)
}
