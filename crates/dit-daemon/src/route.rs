//! Generic event routing between the daemon state machine and the push queue.
//!
//! Tracks the set of active repos and the currently open set, and forwards save, commit, and repo
//! lifecycle events to the optional push [`Queue`]. Host-specific presence / heartbeat logic lives
//! behind [`crate::hooks::DaemonHooks`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::event::{DaemonEvent, OpenSetInfo};
use crate::queue::{Phase, Queue};

/// The repos the daemon tracks and the set the DAW has open.
#[derive(Debug, Default)]
pub struct Tracking {
    pub repos: BTreeSet<PathBuf>,
    pub open: Option<OpenSetInfo>,
}

/// The push queue the router feeds; empty while no remote is attached.
#[derive(Default)]
pub struct Link {
    pub queue: Option<Arc<Queue>>,
}

/// Feeds the generic push queue and [`Tracking`] from the daemon's events.
pub struct Router {
    pub link: Arc<Mutex<Link>>,
    pub tracking: Arc<Mutex<Tracking>>,
}

impl Router {
    pub fn route(&self, event: &DaemonEvent) {
        match event {
            DaemonEvent::SaveRecorded { repo, .. } => self.want(repo, Phase::Saves),
            DaemonEvent::Committed { repo, .. } => self.want(repo, Phase::Commits),
            DaemonEvent::RepoTracked { repo } => {
                self.tracking().repos.insert(repo.clone());
                self.want(repo, Phase::Commits);
            }
            DaemonEvent::RepoUnreachable { repo, .. } => {
                self.tracking().repos.remove(repo);
                if let Some(queue) = &self.link().queue {
                    queue.forget(repo);
                }
            }
            DaemonEvent::OpenSet(open) => {
                self.tracking().open = open.clone();
            }
            _ => {}
        }
    }

    fn want(&self, repo: &Path, phase: Phase) {
        if let Some(queue) = &self.link().queue {
            queue.want(repo, phase);
        }
    }

    fn link(&self) -> std::sync::MutexGuard<'_, Link> {
        self.link
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tracking(&self) -> std::sync::MutexGuard<'_, Tracking> {
        self.tracking
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use dit_core::remote::test_support::{MockServer, Recorded, Reply, remote_to};
    use serde_json::json;

    use super::*;
    use crate::queue::QueueOptions;
    use crate::test_support::{FakeClock, registry};

    #[test]
    fn events_feed_the_queue_and_the_tracking() {
        let server = MockServer::route(|_: &Recorded| Reply::json(200, json!({}).to_string()));
        let clock = FakeClock::default();
        let (events, _heard) = mpsc::channel();
        let queue = Arc::new(Queue::start(
            Arc::new(remote_to(&server)),
            registry(),
            events,
            Arc::new(clock),
            QueueOptions {
                debounce_ms: 3_600_000,
            },
        ));
        let router = Router {
            link: Arc::new(Mutex::new(Link {
                queue: Some(queue.clone()),
            })),
            tracking: Arc::default(),
        };
        let repo = PathBuf::from("/music/Song Project");
        let other = PathBuf::from("/music/Other Project");

        router.route(&DaemonEvent::RepoTracked { repo: repo.clone() });
        assert_eq!(queue.wanted(), [(repo.clone(), Phase::Commits)]);
        router.route(&DaemonEvent::SaveRecorded {
            repo: other.clone(),
            set_id: "s".into(),
            branch: "main".into(),
            file: "Song.fset".into(),
            save: dit_core::ObjectId::from_bytes([1; 32]),
            at: 0,
            unreadable: false,
            origin: crate::event::Origin::Watch,
        });
        assert_eq!(
            queue.wanted(),
            [
                (other.clone(), Phase::Saves),
                (repo.clone(), Phase::Commits)
            ]
        );
        assert_eq!(router.tracking().repos.len(), 1);

        router.route(&DaemonEvent::RepoUnreachable {
            repo: repo.clone(),
            message: "gone".into(),
        });
        assert_eq!(queue.wanted(), [(other, Phase::Saves)]);
        assert!(router.tracking().repos.is_empty());
    }
}
