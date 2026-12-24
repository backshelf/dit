//! Signing a machine in to a remote and talking to it as that machine: the user config naming the
//! remote and the machine, the HTTP client, the token store, the device grant, and the generic
//! [`backend::Remote`] backends ([`HttpRemote`] and [`FolderRemote`]).
//!
//! A sign-in holds a session token and never a password. The token lives in the token store alone: it never reaches
//! the user config, an error message or any output.

mod auth;
#[cfg(feature = "store")]
pub mod backend;
mod client;
#[cfg(feature = "store")]
mod fetch_objects;
#[cfg(feature = "store")]
mod folder;
#[cfg(all(test, feature = "store"))]
mod folder_tests;
#[cfg(feature = "store")]
mod http;
#[cfg(feature = "store")]
mod hub;
#[cfg(target_os = "macos")]
mod keychain;
#[cfg(target_os = "linux")]
mod keyring_linux;
#[cfg(target_os = "windows")]
mod keyring_windows;
pub mod multipart;
#[cfg(feature = "store")]
mod pack;
#[cfg(all(test, feature = "store"))]
mod pack_tests;
#[cfg(feature = "store")]
mod push;
#[cfg(all(test, feature = "store"))]
mod push_tests;
#[cfg(feature = "store")]
mod rebind;
#[cfg(all(test, feature = "store"))]
mod rebind_tests;
#[cfg(feature = "store")]
mod restore;
#[cfg(all(test, feature = "store"))]
mod restore_tests;
#[cfg(feature = "store")]
mod sync;
#[cfg(all(test, feature = "store"))]
mod sync_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use auth::{
    Clock, DeviceCode, Logout, SessionUser, SignedIn, SystemClock, TokenStore, login, logout,
    system_tokens, system_tokens_for, whoami,
};
#[cfg(feature = "store")]
pub use backend::{
    CommitAncestryEntry, CommitSelector, Remote as RemoteBackend, RemoteBranchInfo,
    RemoteCommitInfo, RemoteRepoInfo, RemoteSetInfo,
};
pub use client::{
    Client, HTTPS_DOCS_URL, HUB_PREFIX, Instance, PROTOCOL_VERSION, PROTOCOL_VERSION_HEADER,
    RefusalHandler, Remote, Token, default_http_agent, download_timeout, hub_name, upload_timeout,
};
#[cfg(feature = "store")]
pub use fetch_objects::{FetchError, Object};
#[cfg(feature = "store")]
pub use folder::{FOLDER_REMOTE_FORMAT, FolderManifest, FolderRemote};
#[cfg(feature = "store")]
pub use http::HttpRemote;

/// The rustls crypto provider shared across dit and the dit app.
///
/// `rustls` deprecated `ring::default_provider()` because `ring` does not implement post-quantum
/// key exchange; `ring` is kept so builds do not require `aws-lc-rs`'s CMake/NASM toolchain.
#[allow(deprecated)]
pub fn tls_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
#[cfg(feature = "store")]
pub use hub::{
    AdoptedSet, CommitItem, CommitSave, Held, HubBranchTip, HubCommitRecord, HubRenamedBranch,
    HubRenamedSet, HubRepoBranch, HubSetBranch, HubSetCommit, RepoWithSets, Stored, delete_branch,
    encode_uri_component, get_commit, list_set_branches, list_set_commits, rename_branch,
    rename_set, repo as get_repo,
};
pub use multipart::MultipartError;
#[cfg(feature = "store")]
pub use pack::{
    MAX_OBJECT_BYTES, PACK_TARGET_BYTES, PackError, PackLimit, Place, object_sizes, packs,
    sample_object_sizes, save_objects,
};
#[cfg(feature = "store")]
pub use push::{
    Bound, BranchPush, Pending, PushError, PushOptions, PushProgress, PushReport, SamplesPush,
    pending, push, push_observed, push_to, push_to_observed, pushes_samples, set_push_samples,
    set_push_samples_on, signed_in_to,
};
#[cfg(feature = "store")]
pub use rebind::{RebindError, Rebound, rebind};
#[cfg(feature = "store")]
pub use restore::{
    Progress, RestoreError, Restored, restore, restore_from, restore_from_into, restore_into,
};
#[cfg(feature = "store")]
pub use sync::{
    CloneReport, ClonedBranch, ClonedSet, FetchReport, PullOptions, PullOutcome, PullReport,
    SiblingReason, SyncError, SyncProgress, UpdatedRef, clone, clone_from, default_clone_dir,
    fetch, fetch_from, pull, pull_from,
};

/// dit's per-user config: the instance this machine signs in to and the name it signs in as.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<Instance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// This machine's stable id on the instance; see [`machine_id_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// The accelerator that shows the dit app's panel, e.g. `Alt+Shift+D`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    /// The largest file, in megabytes, the dit app uploads as a render; `0` is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_upload_mb: Option<u64>,
    /// The folders the dit app watches for renders; the home folder when none are listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_roots: Vec<String>,
    /// Folders the render watcher skips, beside the ones it never enters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
    /// Optional OpenAI-compatible LLM endpoint for generating commit messages from set diffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<crate::llm::LlmConfig>,
}

const CONFIG_FILE: &str = "config.toml";

impl UserConfig {
    /// `dit/config.toml` in the platform's config folder (`~/Library/Application Support` on
    /// macOS, `%APPDATA%` on Windows, `$XDG_CONFIG_HOME` on Linux), or `config.toml` inside
    /// `DIT_CONFIG_DIR` when set.
    pub fn default_path() -> Result<PathBuf, RemoteError> {
        if let Some(dir) = std::env::var_os("DIT_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
            return Ok(PathBuf::from(dir).join(CONFIG_FILE));
        }
        dirs::config_dir()
            .map(|dir| dir.join("dit").join(CONFIG_FILE))
            .ok_or(RemoteError::NoConfigDir)
    }

    /// The config at `path`; an empty one when there is no file yet.
    pub fn load(path: &Path) -> Result<Self, RemoteError> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| config_error(path, e)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(config_error(path, error)),
        }
    }

    /// Writes the config to `path`, creating its folder and holding the config's
    /// sibling lockfile so concurrent writers never clobber one another.
    pub fn save(&self, path: &Path) -> Result<(), RemoteError> {
        let _lock = lock_config(path)?;
        self.save_unlocked(path)
    }

    fn save_unlocked(&self, path: &Path) -> Result<(), RemoteError> {
        let text = toml::to_string(self).map_err(|e| config_error(path, e))?;
        crate::atomic::write(path, text.as_bytes()).map_err(|e| config_error(path, e))
    }

    /// Reads the config, lets `change` edit it, and writes it back atomically under
    /// the config's sibling lockfile so concurrent CLI and daemon updates never lose
    /// each other's fields.
    pub fn update<T>(
        path: &Path,
        change: impl FnOnce(&mut UserConfig) -> T,
    ) -> Result<T, RemoteError> {
        Self::try_update(path, |config| Ok(change(config)))
    }

    /// Fallible variant of [`UserConfig::update`], writing the config back only when
    /// `change` succeeds and actually modified it.
    pub fn try_update<T>(
        path: &Path,
        change: impl FnOnce(&mut UserConfig) -> Result<T, RemoteError>,
    ) -> Result<T, RemoteError> {
        let _lock = lock_config(path)?;
        let mut config = Self::load(path)?;
        let before = config.clone();
        let out = change(&mut config)?;
        if config != before {
            config.save_unlocked(path)?;
        }
        Ok(out)
    }

    /// The name this machine signs in as: see [`crate::machine::name`] for the order.
    pub fn machine(&self) -> String {
        crate::machine::name(self.machine.as_deref())
    }

    /// [`UserConfig::machine`] with the value of `DIT_MACHINE` given, not read from this process.
    pub fn machine_with(&self, env: Option<&str>) -> String {
        crate::machine::resolve(self.machine.as_deref(), env)
    }
}

fn config_error(path: &Path, error: impl std::fmt::Display) -> RemoteError {
    RemoteError::Config {
        path: path.display().to_string(),
        reason: error.to_string(),
    }
}

/// How many random bytes a machine id is made of; it is written as twice as many hex digits.
const MACHINE_ID_BYTES: usize = 16;

/// Whether `id` has the shape the instance accepts for a machine id: 16 to 64 letters, digits, `_` or `-`.
pub fn is_machine_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn lock_config(path: &Path) -> Result<fs::File, RemoteError> {
    let folder = path
        .parent()
        .ok_or_else(|| config_error(path, "no folder"))?;
    fs::create_dir_all(folder).map_err(|e| config_error(path, e))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|e| config_error(path, e))?;
    lock.lock().map_err(|e| config_error(path, e))?;
    Ok(lock)
}

/// The id this machine goes by on the instance, kept in the config at `path`. It is made once, from the system's
/// random source, and stays the same however the machine is renamed or signed in again. A missing or malformed id is
/// replaced; the rest of the config is kept.
pub fn machine_id_at(path: &Path) -> Result<String, RemoteError> {
    UserConfig::try_update(path, |config| config.ensure_machine_id(path))
}

impl UserConfig {
    /// This config's machine id, made and set in the config when it has none or a malformed one; the caller saves
    /// the config. `path` names the config in the error.
    fn ensure_machine_id(&mut self, path: &Path) -> Result<String, RemoteError> {
        if let Some(id) = self.machine_id.as_deref().filter(|id| is_machine_id(id)) {
            return Ok(id.to_string());
        }
        let mut random = [0u8; MACHINE_ID_BYTES];
        getrandom::fill(&mut random)
            .map_err(|error| config_error(path, format!("can't make a machine id: {error}")))?;
        let id = hex::encode(random);
        self.machine_id = Some(id.clone());
        Ok(id)
    }
}

/// Drops the machine id from the config at `path`, so the next [`machine_id_at`] makes a new one: a machine signed out
/// or removed on the instance is a new registration when it signs in again.
pub fn forget_machine_id(path: &Path) -> Result<(), RemoteError> {
    UserConfig::update(path, |config| {
        config.machine_id = None;
    })
}

/// A failure talking to a remote or keeping a sign-in. Each message is the one line the cli prints.
#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("`{0}` is not a remote address. Give it as https://<host> or http://<host>:<port>.")]
    BadInstance(String),
    #[error("No remote to sign in to. Run dit login <url>.")]
    NoInstance,
    #[error("Not signed in to {host}. Run dit login.")]
    NotSignedIn { host: String },
    /// The remote refused the stored token.
    #[error("Signed out of {host}. Run dit login.")]
    SignedOut { host: String },
    /// The remote's certificate does not chain to a CA in the system trust store.
    #[error(
        "Can't verify {host}'s certificate. Install its CA: {}",
        HTTPS_DOCS_URL
    )]
    Certificate { host: String },
    /// No answer at all: the host did not resolve, refused the connection or never answered it in time.
    #[error("Can't reach {host}: {reason}")]
    Unreachable { host: String, reason: String },
    /// The host was reached and did not finish answering in time.
    #[error("{host} took too long to answer.")]
    TimedOut { host: String },
    /// The remote answered with a redirect, which dit does not follow: the remote lives at `location`.
    #[error("Unexpected answer from {host}: redirected to {location}; sign in with that address")]
    Redirected { host: String, location: String },
    /// An answer dit does not expect: a status, or a body that is not the JSON it should be.
    #[error("Unexpected answer from {host}: {detail}")]
    Unexpected { host: String, detail: String },
    /// The remote answered a request with an error of its own. `message` is the remote's own words, which is
    /// the line the cli prints; callers branch on `status` and `code`, and read `details`, the error body's
    /// `details` when it has one.
    #[error("{message}")]
    Refused {
        host: String,
        status: u16,
        code: Option<String>,
        details: Option<serde_json::Value>,
        message: String,
    },
    #[error("Sign-in was denied. Not signed in.")]
    Denied,
    #[error("The sign-in code expired. Not signed in.")]
    Expired,
    #[error("dit can't store a sign-in on this platform yet.")]
    NoKeyring,
    #[error("Can't use the keyring: {0}")]
    Keyring(String),
    #[error("{path}: {reason}")]
    Config { path: String, reason: String },
    #[error("This system has no user config folder.")]
    NoConfigDir,
    /// A folder-remote I/O or format failure.
    #[error("{path}: {reason}")]
    Folder { path: String, reason: String },
}
