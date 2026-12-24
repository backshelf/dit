//! The one filesystem watcher: a single notify `RecommendedWatcher` (FSEvents on macOS, inotify on Linux) that
//! fans every event out to subscribers by path prefix.
//!
//! Two recursive streams over overlapping trees would deliver every event twice, so there is only one watcher and
//! it watches the smallest set of roots that covers the subscribers: a subscriber under a root already watched adds
//! nothing, and one above existing roots replaces them. The save watcher subscribes to each repo folder; the render
//! watcher subscribes to the home folder with a filter that drops what it never wants. A subscriber's filter runs on
//! the watcher's own thread before anything is queued, so a busy folder costs a path check, not a channel send.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// One path a filesystem event says changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEvent {
    pub path: PathBuf,
    /// The path was removed or renamed away: it may not be there when looked at. Not every removal says so, and
    /// a path with `removed` unset may already be gone, so a reader checks the file either way.
    pub removed: bool,
}

/// A watcher error reported by the OS backend (for example buffer overflow or watch exhaustion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsError {
    pub message: String,
    pub paths: Vec<PathBuf>,
}

type Filter = Box<dyn Fn(&Path) -> bool + Send + Sync>;

struct Subscriber {
    id: u64,
    prefix: PathBuf,
    filter: Filter,
    sender: Sender<FsEvent>,
}

struct ErrorListener {
    id: u64,
    sender: Sender<FsError>,
}

type Subscribers = Arc<Mutex<Vec<Subscriber>>>;
type ErrorListeners = Arc<Mutex<Vec<ErrorListener>>>;

/// Removes the Windows verbatim prefix (`\\?\` or `\\?\UNC\`) that `std::fs::canonicalize`
/// adds, so canonical prefixes match the ordinary paths `notify` emits.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Path components stripped of Windows verbatim prefixes, case-folded on Windows/macOS and exact on Linux.
pub fn path_components(path: &Path) -> Vec<String> {
    strip_verbatim(path)
        .components()
        .map(|component| {
            let text = component.as_os_str().to_string_lossy();
            #[cfg(any(target_os = "macos", windows))]
            {
                text.to_lowercase()
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                text.into_owned()
            }
        })
        .collect()
}

/// Platform-aware path equality (case-insensitive + verbatim-stripped on Windows/macOS, exact on Linux).
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_components(a) == path_components(b)
}

/// Platform-aware prefix check: whether `path` is `root` or inside it.
pub fn is_under(path: &Path, root: &Path) -> bool {
    path_components(path).starts_with(&path_components(root))
}

/// Strips `root` from `path` using platform-aware component matching, returning the remaining
/// relative path with its original component casing.
pub(crate) fn strip_prefix_folded(path: &Path, root: &Path) -> Option<PathBuf> {
    let stripped = strip_verbatim(path);
    let root_parts = path_components(root);
    let path_parts = path_components(&stripped);
    if !path_parts.starts_with(&root_parts) {
        return None;
    }
    let mut rel = PathBuf::new();
    for component in stripped.components().skip(root_parts.len()) {
        rel.push(component.as_os_str());
    }
    Some(rel)
}

/// Normalizes a slash-separated relative key for platform-aware lookup.
pub(crate) fn fold_rel(rel: &str) -> String {
    let normalized = rel.replace('\\', "/");
    #[cfg(any(target_os = "macos", windows))]
    {
        normalized.to_lowercase()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        normalized
    }
}

/// Sends one notify event to every subscriber whose prefix holds a path of it and whose filter wants the path.
fn dispatch(subscribers: &Subscribers, event: &notify::Event) {
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }
    let subscribers = subscribers.lock().unwrap_or_else(|e| e.into_inner());
    for (at, path) in event.paths.iter().enumerate() {
        let normalized = strip_verbatim(path);
        let removed = match event.kind {
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => true,
            // A rename names where the file was and where it went.
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => at == 0,
            _ => false,
        };
        for subscriber in subscribers.iter() {
            if is_under(&normalized, &subscriber.prefix) && (subscriber.filter)(&normalized) {
                let _ = subscriber.sender.send(FsEvent {
                    path: normalized.clone(),
                    removed,
                });
            }
        }
    }
}

/// Broadcasts a watcher backend error to registered error listeners, pruning disconnected ones.
fn dispatch_error(listeners: &ErrorListeners, error: &notify::Error) {
    let fs_error = FsError {
        message: error.to_string(),
        paths: error.paths.iter().map(|p| strip_verbatim(p)).collect(),
    };
    let mut listeners = listeners.lock().unwrap_or_else(|e| e.into_inner());
    listeners.retain(|listener| listener.sender.send(fs_error.clone()).is_ok());
}

struct WatcherInner {
    watcher: RecommendedWatcher,
    roots: Vec<PathBuf>,
}

/// Computes the minimal covering set of roots from active subscriber prefixes: a prefix is kept iff
/// no other subscriber has an ancestor prefix covering it (deduped via `same_path`).
fn minimal_roots(prefixes: &[PathBuf]) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = Vec::new();
    for prefix in prefixes {
        if kept.iter().any(|existing| is_under(prefix, existing)) {
            continue;
        }
        kept.retain(|existing| !is_under(existing, prefix));
        kept.push(prefix.clone());
    }
    kept
}

/// Reconciles OS-watched roots against the remaining subscriber prefixes: watches any newly needed
/// narrower roots BEFORE unwatching obsolete broader roots so no events are missed during narrowing.
fn reconcile_roots(inner: &mut WatcherInner, subscribers: &Subscribers) {
    let prefixes: Vec<PathBuf> = subscribers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|s| s.prefix.clone())
        .collect();
    let desired = minimal_roots(&prefixes);
    let mut active = Vec::with_capacity(desired.len());
    for root in &desired {
        if inner.roots.iter().any(|r| same_path(r, root))
            || inner.watcher.watch(root, RecursiveMode::Recursive).is_ok()
        {
            active.push(root.clone());
        }
    }
    for old in &inner.roots {
        if !active.iter().any(|r| same_path(r, old)) {
            let _ = inner.watcher.unwatch(old);
        }
    }
    inner.roots = active;
}

pub struct Fswatch {
    inner: Arc<Mutex<WatcherInner>>,
    subscribers: Subscribers,
    error_listeners: ErrorListeners,
    next: AtomicU64,
}

/// A subscription; dropping it ends it and unwatches any roots no longer needed by remaining
/// subscribers (re-watching narrower roots first when a broader subscription like `$HOME` drops).
pub struct Subscription {
    id: u64,
    subscribers: Subscribers,
    inner: Arc<Mutex<WatcherInner>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Acquire `inner` before `subscribers` to match `Fswatch::subscribe` lock ordering.
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|subscriber| subscriber.id != self.id);
        reconcile_roots(&mut inner, &self.subscribers);
    }
}

/// A watcher error listener registration; dropping it unregisters the listener and closes its channel.
pub struct ErrorSubscription {
    id: u64,
    listeners: ErrorListeners,
}

impl Drop for ErrorSubscription {
    fn drop(&mut self) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|listener| listener.id != self.id);
    }
}

impl Fswatch {
    pub fn new() -> notify::Result<Fswatch> {
        let subscribers: Subscribers = Arc::default();
        let error_listeners: ErrorListeners = Arc::default();
        let watcher = {
            let subscribers = subscribers.clone();
            let error_listeners = error_listeners.clone();
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
                Ok(event) => dispatch(&subscribers, &event),
                Err(error) => dispatch_error(&error_listeners, &error),
            })?
        };
        Ok(Fswatch {
            inner: Arc::new(Mutex::new(WatcherInner {
                watcher,
                roots: Vec::new(),
            })),
            subscribers,
            error_listeners,
            next: AtomicU64::new(1),
        })
    }

    /// Registers a listener to receive OS watcher errors (overflows, watch-limit exhaustion, etc.).
    /// Dropping the returned [`ErrorSubscription`] unregisters the listener and closes its channel.
    pub fn on_error(&self, sender: Sender<FsError>) -> ErrorSubscription {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.error_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ErrorListener { id, sender });
        ErrorSubscription {
            id,
            listeners: self.error_listeners.clone(),
        }
    }

    /// Sends `sender` an [`FsEvent`] for every change under `prefix` that `filter` accepts, watching `prefix`
    /// recursively unless a folder above it already is. `prefix` should be canonical (FSEvents reports real paths).
    pub fn subscribe(
        &self,
        prefix: &Path,
        filter: impl Fn(&Path) -> bool + Send + Sync + 'static,
        sender: Sender<FsEvent>,
    ) -> notify::Result<Subscription> {
        let prefix = strip_verbatim(prefix);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::watch_locked(&mut inner, &prefix)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Subscriber {
                id,
                prefix,
                filter: Box::new(filter),
                sender,
            });
        Ok(Subscription {
            id,
            subscribers: self.subscribers.clone(),
            inner: self.inner.clone(),
        })
    }

    /// Makes sure `prefix` is covered by a root. Roots below it are unwatched in favour of it.
    fn watch_locked(inner: &mut WatcherInner, prefix: &Path) -> notify::Result<()> {
        if inner.roots.iter().any(|root| is_under(prefix, root)) {
            return Ok(());
        }
        inner.watcher.watch(prefix, RecursiveMode::Recursive)?;
        let mut to_unwatch = Vec::new();
        inner.roots.retain(|root| {
            let covered = is_under(root, prefix);
            if covered {
                to_unwatch.push(root.clone());
            }
            !covered
        });
        for root in to_unwatch {
            let _ = inner.watcher.unwatch(&root);
        }
        inner.roots.push(prefix.to_path_buf());
        Ok(())
    }

    /// The folders being watched.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .roots
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use notify::event::{AccessKind, CreateKind, RemoveKind};

    use super::*;

    fn event(kind: EventKind, paths: &[&str]) -> notify::Event {
        let mut event = notify::Event::new(kind);
        for path in paths {
            event = event.add_path(PathBuf::from(path));
        }
        event
    }

    fn subscribe(
        subscribers: &Subscribers,
        id: u64,
        prefix: &str,
        filter: impl Fn(&Path) -> bool + Send + Sync + 'static,
    ) -> mpsc::Receiver<FsEvent> {
        let (sender, receiver) = mpsc::channel();
        subscribers.lock().unwrap().push(Subscriber {
            id,
            prefix: strip_verbatim(Path::new(prefix)),
            filter: Box::new(filter),
            sender,
        });
        receiver
    }

    #[test]
    fn an_event_goes_to_each_subscriber_whose_prefix_holds_it_and_whose_filter_wants_it() {
        let subscribers: Subscribers = Arc::default();
        let repo = subscribe(&subscribers, 1, "/p/A Project", |_| true);
        let home = subscribe(&subscribers, 2, "/p", |path| {
            path.extension().is_some_and(|e| e == "wav")
        });
        let elsewhere = subscribe(&subscribers, 3, "/q", |_| true);

        dispatch(
            &subscribers,
            &event(
                EventKind::Create(CreateKind::File),
                &["/p/A Project/a.als", "/p/A Project/x.wav"],
            ),
        );

        assert_eq!(repo.try_iter().count(), 2);
        let wavs: Vec<_> = home.try_iter().map(|e| e.path).collect();
        assert_eq!(wavs, [PathBuf::from("/p/A Project/x.wav")]);
        assert_eq!(elsewhere.try_iter().count(), 0);
    }

    #[test]
    fn a_prefix_is_a_folder_not_a_string_prefix() {
        let subscribers: Subscribers = Arc::default();
        let repo = subscribe(&subscribers, 1, "/p/A Project", |_| true);
        dispatch(
            &subscribers,
            &event(
                EventKind::Create(CreateKind::File),
                &["/p/A Project 2/a.als"],
            ),
        );
        assert_eq!(repo.try_iter().count(), 0);
    }

    #[test]
    fn removals_and_the_from_side_of_a_rename_are_marked_removed() {
        let subscribers: Subscribers = Arc::default();
        let all = subscribe(&subscribers, 1, "/p", |_| true);
        dispatch(
            &subscribers,
            &event(EventKind::Remove(RemoveKind::File), &["/p/a"]),
        );
        dispatch(
            &subscribers,
            &event(
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                &["/p/b"],
            ),
        );
        dispatch(
            &subscribers,
            &event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/p/c", "/p/d"],
            ),
        );
        dispatch(
            &subscribers,
            &event(
                EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any)),
                &["/p/e"],
            ),
        );

        let seen: Vec<(String, bool)> = all
            .try_iter()
            .map(|e| (e.path.display().to_string(), e.removed))
            .collect();
        assert_eq!(
            seen,
            [
                ("/p/a", true),
                ("/p/b", true),
                ("/p/c", true),
                ("/p/d", false),
                ("/p/e", false)
            ]
            .map(|(p, r)| (p.to_string(), r))
        );
    }

    #[test]
    fn reads_are_not_changes() {
        let subscribers: Subscribers = Arc::default();
        let all = subscribe(&subscribers, 1, "/p", |_| true);
        dispatch(
            &subscribers,
            &event(EventKind::Access(AccessKind::Any), &["/p/a"]),
        );
        assert_eq!(all.try_iter().count(), 0);
    }

    #[test]
    fn dropping_a_subscription_stops_its_events() {
        let fswatch = Fswatch::new().unwrap();
        let receiver = subscribe(&fswatch.subscribers, 7, "/p", |_| true);
        drop(Subscription {
            id: 7,
            subscribers: fswatch.subscribers.clone(),
            inner: fswatch.inner.clone(),
        });
        dispatch(
            &fswatch.subscribers,
            &event(EventKind::Create(CreateKind::File), &["/p/a"]),
        );
        assert_eq!(receiver.try_iter().count(), 0);
    }

    #[test]
    fn windows_verbatim_prefix_matches_ordinary_event_paths() {
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\C:\Projects\Song Project")),
            PathBuf::from(r"C:\Projects\Song Project")
        );
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\server\share\Song.als")),
            PathBuf::from(r"\\server\share\Song.als")
        );

        let subscribers: Subscribers = Arc::default();
        let repo = subscribe(&subscribers, 1, r"\\?\/p/Song Project", |_| true);
        dispatch(
            &subscribers,
            &event(
                EventKind::Create(CreateKind::File),
                &["/p/Song Project/Song.als"],
            ),
        );
        let events: Vec<_> = repo.try_iter().collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].path, PathBuf::from("/p/Song Project/Song.als"));

        #[cfg(windows)]
        {
            let win_subscribers: Subscribers = Arc::default();
            let win_repo = subscribe(&win_subscribers, 1, r"\\?\C:\Projects\Song Project", |_| {
                true
            });
            dispatch(
                &win_subscribers,
                &event(
                    EventKind::Create(CreateKind::File),
                    &[r"C:\Projects\Song Project\Song.als"],
                ),
            );
            let win_events: Vec<_> = win_repo.try_iter().collect();
            assert_eq!(win_events.len(), 1);
            assert_eq!(
                win_events[0].path,
                PathBuf::from(r"C:\Projects\Song Project\Song.als")
            );

            // Case-mismatched drive/folder still matches on Windows.
            dispatch(
                &win_subscribers,
                &event(
                    EventKind::Create(CreateKind::File),
                    &[r"c:\projects\song project\Song.als"],
                ),
            );
            assert_eq!(win_repo.try_iter().count(), 1);
        }
    }

    #[test]
    fn dispatch_error_notifies_listeners_and_prunes_closed_ones() {
        let listeners: ErrorListeners = Arc::default();
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        listeners
            .lock()
            .unwrap()
            .push(ErrorListener { id: 1, sender: tx1 });
        listeners
            .lock()
            .unwrap()
            .push(ErrorListener { id: 2, sender: tx2 });
        drop(rx2);

        let err = notify::Error::generic("buffer overflow")
            .add_path(PathBuf::from(r"\\?\/p/Song Project"));
        dispatch_error(&listeners, &err);

        let got = rx1.try_recv().expect("listener must receive watcher error");
        assert!(got.message.contains("buffer overflow"));
        assert_eq!(got.paths, vec![PathBuf::from("/p/Song Project")]);
        assert_eq!(listeners.lock().unwrap().len(), 1);
    }

    #[test]
    fn dropping_error_subscription_unregisters_listener_and_disconnects_channel() {
        let fswatch = Fswatch::new().unwrap();
        let (tx, rx) = mpsc::channel();
        let sub = fswatch.on_error(tx);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(sub);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn dropping_broader_subscription_unwatches_parent_and_restores_narrower_root() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("exports");
        std::fs::create_dir_all(&child).unwrap();
        let root_canon = strip_verbatim(&root.path().canonicalize().unwrap());
        let child_canon = strip_verbatim(&child.canonicalize().unwrap());

        let fswatch = Fswatch::new().unwrap();
        let (tx1, _rx1) = mpsc::channel();
        let (tx2, _rx2) = mpsc::channel();

        let sub_child = fswatch.subscribe(&child_canon, |_| true, tx1).unwrap();
        assert_eq!(fswatch.roots(), vec![child_canon.clone()]);

        // Broader subscription collapses roots to the parent.
        let sub_parent = fswatch.subscribe(&root_canon, |_| true, tx2).unwrap();
        assert_eq!(fswatch.roots(), vec![root_canon.clone()]);

        // Dropping the broader subscription unwatches the parent and re-watches the child.
        drop(sub_parent);
        assert_eq!(fswatch.roots(), vec![child_canon]);

        // Dropping the last subscription unwatches everything.
        drop(sub_child);
        assert!(fswatch.roots().is_empty());
    }
}
