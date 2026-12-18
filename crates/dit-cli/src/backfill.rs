//! `dit backfill`: generic local DAW project folder discovery.
//!
//! Lists the DAW project folders found under `--in <ROOT>...` (or under each registered DAW's
//! default project roots and `~/Music`), newest save first, with set counts, total size, whether
//! the folder is already tracked, and whether it sits inside a cloud-sync folder.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use dit_core::{Registry, RepoList};
use dit_daemon::discover::{find_projects, project_facts};
use serde::Serialize;

use crate::commands::CliError;
use crate::context::{Context, RemoteSource};

fn error(message: impl ToString) -> CliError {
    CliError(message.to_string())
}

/// `repos.toml`, the list of repos the daemon tracks, beside the user config.
fn repos_path(source: &dyn RemoteSource) -> Result<PathBuf, CliError> {
    Ok(source
        .config_path()
        .map_err(error)?
        .with_file_name("repos.toml"))
}

/// The project folders a search found; `--json` prints the array and nothing else.
#[derive(Serialize)]
#[serde(transparent)]
pub struct Listed {
    pub folders: Vec<Found>,
    /// The home folder, which text writes as `~`.
    #[serde(skip)]
    pub home: Option<PathBuf>,
}

/// A project folder and what it holds.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    pub path: String,
    pub sets: usize,
    pub bytes: u64,
    /// The time of the folder's newest save, milliseconds since the epoch.
    pub newest: Option<i64>,
    /// The folder is a repo already: on the list the daemon watches, or holding a `.dit/`.
    pub already: bool,
    /// The sync service the folder sits in, which can disturb files dit has open.
    pub synced_by: Option<String>,
}

/// The folders to search when none were named: each DAW's own list of project folders, and `~/Music`.
fn default_roots(registry: &Registry, home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = home else {
        return Vec::new();
    };
    let mut roots: Vec<PathBuf> = registry
        .all()
        .iter()
        .flat_map(|daw| daw.project_roots(home).unwrap_or_default())
        .collect();
    roots.push(home.join("Music"));
    roots
}

/// Lists the project folders under `roots` (resolved against `cwd`), or under the default roots with none named:
/// newest save first, then by path.
pub fn list(cx: &mut Context, cwd: &Path, roots: &[PathBuf]) -> Result<Listed, CliError> {
    let repos = RepoList::load(&repos_path(cx.remote)?).map_err(error)?;
    let home = crate::context::home_dir();
    let registry = dit_daws::registry();
    let roots: Vec<PathBuf> = if roots.is_empty() {
        default_roots(&registry, home.as_deref())
    } else {
        roots.iter().map(|root| cwd.join(root)).collect()
    };
    let mut searched = HashSet::new();
    let cancel = AtomicBool::new(false);
    let mut seen = HashSet::new();
    let mut facts = Vec::new();
    for root in roots {
        if !root.is_dir() || !searched.insert(root.clone()) {
            continue;
        }
        for daw in registry.all() {
            for folder in find_projects(&root, *daw, &cancel, &mut |_| {}) {
                let Ok(canonical) = folder.canonicalize() else {
                    continue;
                };
                if !seen.insert(canonical) {
                    continue;
                }
                match project_facts(&folder, *daw, &repos) {
                    Ok(found) => facts.push(found),
                    Err(error) => cx.say(format!("skipping {}: {error}", folder.display())),
                }
            }
        }
    }
    facts.sort_by(|a, b| b.newest.cmp(&a.newest).then_with(|| a.path.cmp(&b.path)));
    let folders = facts
        .into_iter()
        .map(|facts| Found {
            path: facts.path.display().to_string(),
            sets: facts.sets,
            bytes: facts.bytes,
            newest: facts.newest,
            already: facts.already,
            synced_by: facts.synced_by.map(str::to_string),
        })
        .collect();
    // The folders found are canonical paths, so the home they are shown relative to is too.
    let home = home.map(|home| home.canonicalize().unwrap_or(home));
    Ok(Listed { folders, home })
}
