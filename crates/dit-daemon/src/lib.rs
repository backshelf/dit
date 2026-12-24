//! What the dit daemon does without a window: the parts that watch, count, record, and decide,
//! written so a test can drive them with an injected [`Clock`] and no DAW, screen, or network.
//!
//! [`daemon::Daemon`] is the state machine fed [`event::Input`]s and answering with
//! [`event::DaemonEvent`]s and [`hooks::DaemonHooks`] callbacks; [`runner::start_core`] puts it on
//! a worker thread beside the filesystem watcher, DAW script listener, pollers, and generic push
//! queue using any [`hooks::DaemonHooks`] implementation (defaulting to [`hooks::NoopHooks`] for
//! headless use in `ditd`).

pub mod backoff;
pub mod catchup;
pub mod checkpoint;
pub mod daemon;
pub mod discover;
pub mod event;
pub mod exclude;
pub mod fswatch;
pub mod headless;
pub mod hooks;
pub mod jsonfile;
pub mod openset;
pub mod queue;
pub mod rename;
pub mod route;
pub mod runner;
pub mod script;
pub mod segments;
pub mod settle;
pub mod title;

#[cfg(test)]
mod test_support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use daemon::{Config, Daemon};
pub use event::{DaemonEvent, Input};
pub use hooks::{
    CommitEvent, DEFAULT_HEARTBEAT_INTERVAL_MS, DaemonHooks, HeartbeatTick, HookContext, NoopHooks,
    RenderFound, SaveEvent,
};
pub use rename::RenameProposal;
pub use runner::{CoreOptions, CoreRunning, start_core};

/// Milliseconds since the epoch. Injected so tests own the time.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;

    /// Upper bound on how long a worker sleeps while waiting for a deadline on this clock.
    /// Production wall clocks return `None` to wait for the exact deadline; fake test clocks
    /// return a short cap so simulated time advances are observed promptly.
    fn max_wait(&self) -> Option<Duration> {
        None
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64)
    }
}
