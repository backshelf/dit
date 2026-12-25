//! `dit remote`, `dit remote -v`, `dit remote add <path>`, and `dit remote set <url>`.

use std::path::{Path, PathBuf};

use dit_core::remote::{
    self, FolderRemote, RebindError, Rebound, RemoteBackend, RemoteError, UserConfig,
};
use dit_core::{PushSamples, RemoteTarget};
use serde::Serialize;

use crate::commands::{CliError, open};
use crate::context::Context;

impl From<RebindError> for CliError {
    fn from(error: RebindError) -> Self {
        CliError(error.to_string())
    }
}

/// What `dit remote` / `dit remote -v` reports from `.dit/config.toml` (offline).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteShowResult {
    pub bound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip)]
    pub verbose: bool,
}

/// What `dit remote add <path>` reports.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAddedResult {
    pub path: PathBuf,
    pub daw: String,
    pub initialized: bool,
}

/// Opens a [`FolderRemote`] at `path` stamped with this machine's configured name and id
/// (best-effort from `config.toml`; never requires login or a keyring).
pub(crate) fn open_folder_remote(cx: &Context, path: &Path) -> Result<FolderRemote, RemoteError> {
    let mut folder = FolderRemote::open(path)?;
    let (machine, machine_id) = folder_machine_identity(cx);
    folder = folder.with_machine(machine);
    if let Some(id) = machine_id {
        folder = folder.with_machine_id(id);
    }
    Ok(folder)
}

fn folder_machine_identity(cx: &Context) -> (String, Option<String>) {
    let config = cx
        .remote
        .config_path()
        .ok()
        .and_then(|path| UserConfig::load(&path).ok());
    let env_machine = cx.env.machine.as_deref();
    let machine = match &config {
        Some(cfg) => cfg.machine_with(env_machine),
        None => dit_core::machine::resolve(None, env_machine),
    };
    let machine_id = config.and_then(|cfg| cfg.machine_id);
    (machine, machine_id)
}

/// Shows the repo's remote binding offline (`dit remote` / `dit remote -v`).
pub fn show(cx: &Context, cwd: &Path, verbose: bool) -> Result<RemoteShowResult, CliError> {
    let repo = open(cx, cwd)?;
    match repo.remote_target()? {
        Some(RemoteTarget::Hub(binding)) => {
            let instance = binding.instance.trim_end_matches('/').to_string();
            let url = format!("{instance}/repos/{}", binding.repo);
            Ok(RemoteShowResult {
                bound: true,
                name: Some("hub".to_string()),
                instance: Some(instance),
                repo_id: Some(binding.repo),
                path: None,
                url: Some(url),
                verbose,
            })
        }
        Some(RemoteTarget::Folder(path)) => {
            let display = path.display().to_string();
            Ok(RemoteShowResult {
                bound: true,
                name: Some("folder".to_string()),
                instance: None,
                repo_id: None,
                path: Some(display.clone()),
                url: Some(display),
                verbose,
            })
        }
        None => Ok(RemoteShowResult {
            bound: false,
            name: None,
            instance: None,
            repo_id: None,
            path: None,
            url: None,
            verbose,
        }),
    }
}

/// Initializes (if needed) a bare folder remote at `path` and binds the current repo to it.
pub fn add(cx: &Context, cwd: &Path, path: &Path) -> Result<RemoteAddedResult, CliError> {
    let raw = path.to_string_lossy();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Err(CliError(
            "Pass a filesystem path to `dit remote add <path>`. For an HTTP hub, run `dit login <url>`, then bind this repo with your hub integration or clone an existing hub repo with `dit clone`.".to_string(),
        ));
    }
    let repo = open(cx, cwd)?;
    let target = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let existed = target.join("dit-remote.toml").exists();
    let repo_name = repo
        .root()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let folder = FolderRemote::init(&target, repo.daw().id(), repo_name.as_deref())
        .map_err(|e| CliError(e.to_string()))?;
    repo.bind_folder_remote(folder.root())?;
    let info = folder.inspect().map_err(|e| CliError(e.to_string()))?;
    repo.cache_push_samples(PushSamples {
        enabled: info.push_samples.enabled,
        forced: info.push_samples.forced,
    })?;
    Ok(RemoteAddedResult {
        path: folder.root().to_path_buf(),
        daw: repo.daw().id().to_string(),
        initialized: !existed,
    })
}

/// Binds the repo to the remote at `url`, keeping the hub repo it pushes to.
pub fn set(cx: &Context, cwd: &Path, url: &str) -> Result<Rebound, CliError> {
    let repo = open(cx, cwd)?;
    Ok(remote::rebind(&repo, url, || cx.remote.open())?)
}
