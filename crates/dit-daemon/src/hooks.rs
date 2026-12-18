//! Host-application extension hooks for `dit-daemon`.
//!
//! [`DaemonHooks`] lets an embedding host react to the daemon's lifecycle events — saves
//! recorded, commits, sets opened and closed, candidate renders found, and periodic heartbeat
//! ticks — without coupling the generic daemon loop to any specific host service.
//!
//! Headless callers (`ditd`, tests) use [`NoopHooks`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Sender;

use dit_core::{CommitKind, ObjectId, Registry};

use crate::Clock;
use crate::event::{DaemonEvent, OpenSetInfo, Origin};
use crate::fswatch::Fswatch;

/// Default interval between [`DaemonHooks::on_heartbeat_tick`] calls (30 s).
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: i64 = 30_000;

/// Shared resources handed to [`DaemonHooks::on_start`] when a runner starts the daemon.
///
/// Extensions that need whole-home filesystem watching (such as a render watcher) subscribe
/// directly to [`HookContext::fswatch`], and extensions that surface events to an embedding UI
/// send them onto [`HookContext::events`].
#[derive(Clone)]
pub struct HookContext {
    pub registry: Registry,
    pub home: PathBuf,
    pub repos_file: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub fswatch: Arc<Fswatch>,
    pub events: Sender<DaemonEvent>,
}

/// Payload passed to [`DaemonHooks::on_save_recorded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveEvent {
    pub repo: PathBuf,
    pub set_id: String,
    pub branch: String,
    /// Relative path to the set file within `repo`, using `/` separators.
    pub file: String,
    pub save: ObjectId,
    /// File modification timestamp in milliseconds since the epoch.
    pub at: i64,
    pub unreadable: bool,
    pub origin: Origin,
}

/// Payload passed to [`DaemonHooks::on_committed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitEvent {
    pub repo: PathBuf,
    pub set_id: String,
    pub branch: String,
    pub commit: ObjectId,
    pub kind: CommitKind,
    pub message: String,
}

/// Payload passed to [`DaemonHooks::on_render_found`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderFound {
    /// Path to the candidate audio file.
    pub path: PathBuf,
    /// The tracked repo containing `path`, if it sits inside a tracked project folder.
    pub repo: Option<PathBuf>,
    /// Daemon clock timestamp (milliseconds since the epoch) when the file was observed.
    pub at: i64,
}

/// Payload passed to [`DaemonHooks::on_heartbeat_tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatTick {
    /// Daemon clock timestamp (milliseconds since the epoch).
    pub now_ms: i64,
    /// Canonical paths of every repo currently tracked by the daemon.
    pub tracked_repos: Vec<PathBuf>,
    /// The set currently open in the DAW (excluding `Signal::Saves` fallback), if any.
    pub open_set: Option<OpenSetInfo>,
    /// Whether any registered DAW is currently detected as running.
    pub live_running: bool,
}

/// Lifecycle extension trait for host applications embedding `dit-daemon`.
///
/// Every method defaults to a no-op so hosts only implement the events they care about and
/// headless deployments can pass [`NoopHooks`].
///
/// Hook methods are invoked synchronously from the daemon worker thread (or runner startup and
/// shutdown for [`on_start`](DaemonHooks::on_start) / [`on_stop`](DaemonHooks::on_stop)), so
/// implementations must return promptly and perform blocking network or disk work on background
/// threads of their own.
pub trait DaemonHooks: Send + Sync + 'static {
    /// Called once during runner startup after shared resources (`fswatch`, `clock`, `events`) are
    /// initialized and before background threads are spawned. Returning an error aborts startup
    /// cleanly without leaking threads.
    fn on_start(&self, _ctx: &HookContext) -> io::Result<()> {
        Ok(())
    }

    /// Called once during runner shutdown after the daemon worker and helper threads have joined.
    fn on_stop(&self) {}

    /// A repo was opened and added to the daemon's tracked set.
    fn on_repo_tracked(&self, _repo: &Path) {}

    /// A configured repo could not be opened (moved, deleted, drive unmounted).
    fn on_repo_unreachable(&self, _repo: &Path, _message: &str) {}

    /// A save was recorded in a tracked repo (watch, catch-up, or adopt).
    fn on_save_recorded(&self, _event: &SaveEvent) {}

    /// A checkpoint commit was recorded by the daemon.
    fn on_committed(&self, _event: &CommitEvent) {}

    /// A DAW set became the active open set (or its tracked repo/set identity resolved).
    fn on_set_opened(&self, _info: &OpenSetInfo) {}

    /// The previously active open set closed or was replaced by another set.
    fn on_set_closed(&self, _info: &OpenSetInfo) {}

    /// A candidate audio render file was observed in a watched repo or delivered via
    /// [`crate::event::Input::RenderFound`].
    fn on_render_found(&self, _event: &RenderFound) {}

    /// Fired periodically on the daemon's heartbeat interval (default 30 s).
    fn on_heartbeat_tick(&self, _tick: &HeartbeatTick) {}
}

/// Default no-op [`DaemonHooks`] implementation for headless `ditd` and tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopHooks;

impl DaemonHooks for NoopHooks {}
