//! Puts the generic [`Daemon`] on a worker thread with everything that feeds it: the filesystem
//! watcher, the DAW script listener, a ticker, a poller for the DAW's log and window list, the
//! generic push queue, and an injected [`DaemonHooks`] extension.
//!
//! One thread, the worker, owns the [`Daemon`] and every repo mutation. The others turn what they
//! observe into [`Input`]s, blocking on channels or condition variables until work or shutdown
//! arrives.
//!
//! Host-specific extensions plug in via [`DaemonHooks`]; [`start_core`] and [`CoreRunning`] stay
//! completely generic.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use dit_core::Registry;
use dit_core::remote::Remote;

use crate::Clock;
use crate::daemon::{Config, Daemon};
use crate::event::{DaemonEvent, Input};
use crate::fswatch::{ErrorSubscription, FsError, FsEvent, Fswatch};
use crate::hooks::{DEFAULT_HEARTBEAT_INTERVAL_MS, DaemonHooks, HookContext};
use crate::queue::{Phase, Queue, QueueOptions};
use crate::route::{Link, Router, Tracking};
use crate::script::{ScriptEvent, ScriptServer};
use crate::title;

/// Runtime options for the generic, hook-driven daemon runner ([`start_core`]).
pub struct CoreOptions {
    /// The DAW script's folder, where the port file goes; `None` runs without the listener.
    pub script_folder: Option<PathBuf>,
    /// The version the script's greeting names.
    pub app_version: String,
    /// How often the daemon is ticked.
    pub tick: Duration,
    /// How often the DAW's log and window list are read.
    pub poll: Duration,
    /// Interval between [`DaemonHooks::on_heartbeat_tick`] calls (in ms; `<= 0` disables ticks).
    pub heartbeat_interval_ms: i64,
    /// Optional remote connection for the generic push queue; `None` runs without network pushing.
    pub remote: Option<Arc<Remote>>,
    /// How the push queue paces itself.
    pub queue: QueueOptions,
}

impl Default for CoreOptions {
    fn default() -> Self {
        CoreOptions {
            script_folder: None,
            app_version: String::new(),
            tick: Duration::from_secs(1),
            poll: Duration::from_secs(5),
            heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            remote: None,
            queue: QueueOptions::default(),
        }
    }
}

/// Thread-safe push-queue lifecycle coordinator shared by [`CoreRunning`] methods and host adapters.
pub struct RemoteLifecycle {
    lifecycle: Mutex<()>,
    queue: Mutex<Option<Arc<Queue>>>,
    wiring: RemoteWiring,
}

impl RemoteLifecycle {
    fn lock_lifecycle(&self) -> MutexGuard<'_, ()> {
        self.lifecycle.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn queue(&self) -> MutexGuard<'_, Option<Arc<Queue>>> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn detach_locked(&self) {
        let queue = self.queue().take();
        {
            let mut link = self.wiring.link.lock().unwrap_or_else(|p| p.into_inner());
            link.queue = None;
        }
        drop(queue);
    }

    pub fn attach(&self, remote: Arc<Remote>) {
        let _guard = self.lock_lifecycle();
        self.detach_locked();
        let queue = self.wiring.build(remote);
        *self.queue() = Some(queue);
    }

    pub fn detach(&self) {
        let _guard = self.lock_lifecycle();
        self.detach_locked();
    }

    pub fn has_remote(&self) -> bool {
        self.queue().is_some()
    }

    pub fn hold(&self, repo: &Path) {
        let _guard = self.lock_lifecycle();
        self.wiring
            .held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(repo.to_path_buf());
        if let Some(queue) = &*self.queue() {
            queue.hold(repo);
        }
    }

    pub fn release(&self, repo: &Path) {
        let _guard = self.lock_lifecycle();
        self.wiring
            .held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(repo);
        if let Some(queue) = &*self.queue() {
            queue.release(repo);
        }
    }

    pub fn held(&self) -> BTreeSet<PathBuf> {
        self.wiring
            .held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn push(&self, repo: &Path, phase: Phase) {
        if let Some(queue) = &*self.queue() {
            queue.want(repo, phase);
        }
    }

    pub fn sign_in(&self, remote: Arc<Remote>) {
        if let Some(queue) = &*self.queue() {
            queue.resume(remote);
        }
    }
}

struct RemoteWiring {
    registry: Registry,
    clock: Arc<dyn Clock>,
    events: Sender<DaemonEvent>,
    tracking: Arc<Mutex<Tracking>>,
    queue: QueueOptions,
    held: Mutex<BTreeSet<PathBuf>>,
    link: Arc<Mutex<Link>>,
}

impl RemoteWiring {
    fn build(&self, remote: Arc<Remote>) -> Arc<Queue> {
        let queue = Arc::new(Queue::start(
            remote,
            self.registry.clone(),
            self.events.clone(),
            self.clock.clone(),
            self.queue,
        ));
        for repo in self.held.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            queue.hold(repo);
        }
        let tracked: Vec<PathBuf> = self
            .tracking
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repos
            .iter()
            .cloned()
            .collect();
        for repo in &tracked {
            queue.want(repo, Phase::Commits);
        }
        let mut link = self.link.lock().unwrap_or_else(|p| p.into_inner());
        link.queue = Some(queue.clone());
        drop(link);
        queue
    }
}

/// Shared shutdown signal backed by a `Mutex<bool>` and `Condvar` so periodic helper threads
/// sleep for their full interval and wake immediately on shutdown.
struct StopSignal {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        StopSignal {
            stopped: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    fn trigger(&self) {
        let mut stopped = self.stopped.lock().unwrap_or_else(|p| p.into_inner());
        *stopped = true;
        self.changed.notify_all();
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits for up to `duration`, returning `true` immediately when shutdown is triggered.
    fn wait_timeout(&self, duration: Duration) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(|p| p.into_inner());
        let (stopped, _) = self
            .changed
            .wait_timeout_while(stopped, duration, |stopped| !*stopped)
            .unwrap_or_else(|p| p.into_inner());
        *stopped
    }
}

/// A running generic daemon (with any [`DaemonHooks`] implementation). Dropping it stops it cleanly.
pub struct CoreRunning {
    inputs: Sender<Input>,
    events: Option<Receiver<DaemonEvent>>,
    fswatch: Arc<Fswatch>,
    stop: Arc<StopSignal>,
    worker: Option<JoinHandle<()>>,
    threads: Vec<JoinHandle<()>>,
    remote: Arc<RemoteLifecycle>,
    hooks: Arc<dyn DaemonHooks>,
    stopped: bool,
    fs_err_sub: Option<ErrorSubscription>,
    script: Option<ScriptServer>,
}

impl CoreRunning {
    /// Sends the daemon an input (adopting or adding a repo, injecting an event, etc.).
    pub fn send(&self, input: Input) {
        let _ = self.inputs.send(input);
    }

    /// What the daemon reports.
    pub fn events(&self) -> &Receiver<DaemonEvent> {
        self.events.as_ref().expect("events receiver already taken")
    }

    /// Takes ownership of the daemon's event receiver, e.g. to multiplex it with host-specific
    /// extension events in a wrapper runner.
    pub fn take_events(&mut self) -> Option<Receiver<DaemonEvent>> {
        self.events.take()
    }

    /// The shared filesystem watcher.
    pub fn fswatch(&self) -> Arc<Fswatch> {
        self.fswatch.clone()
    }

    /// Attaches a remote connection to the push queue, replacing any previous one.
    /// Every tracked repo is wanted pushed at [`Phase::Commits`].
    pub fn attach_remote(&self, remote: Arc<Remote>) {
        self.remote.attach(remote);
    }

    /// Detaches the push queue, waiting for any push in flight. Saves continue being recorded locally.
    pub fn detach_remote(&self) {
        self.remote.detach();
    }

    /// Whether a remote push queue is currently attached.
    pub fn has_remote(&self) -> bool {
        self.remote.has_remote()
    }

    /// Keeps the push queue off `repo`, now and across future remote attaches, until [`CoreRunning::release`].
    pub fn hold(&self, repo: &Path) {
        self.remote.hold(repo);
    }

    /// Lifts a hold placed by [`CoreRunning::hold`].
    pub fn release(&self, repo: &Path) {
        self.remote.release(repo);
    }

    /// Snapshot of currently held repo paths.
    pub fn held(&self) -> BTreeSet<PathBuf> {
        self.remote.held()
    }

    /// Wants `repo` pushed as far as `phase`. No-op when no remote is attached.
    pub fn push(&self, repo: &Path, phase: Phase) {
        self.remote.push(repo, phase);
    }

    /// Resumes the push queue with a refreshed `remote` after [`DaemonEvent::SignedOut`].
    pub fn sign_in(&self, remote: Arc<Remote>) {
        self.remote.sign_in(remote);
    }

    /// Shared push-queue coordinator for adapters that serialize hub transitions across threads.
    pub fn remote_lifecycle(&self) -> Arc<RemoteLifecycle> {
        self.remote.clone()
    }

    /// Stops the worker, helper threads, push queue, and invokes [`DaemonHooks::on_stop`].
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop.trigger();
        let _ = self.inputs.send(Input::Stop);
        // Join the worker first so `Daemon` drops `daemon_tx`, `fs_tx`, and all `Fswatch`
        // `Subscription` handles, closing `daemon_rx` and `fs_rx`.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // Drop remaining upstream producers before joining helper threads so `fs_err_rx` and
        // `script_rx` disconnect immediately.
        self.fs_err_sub.take();
        self.script.take();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.remote.detach();
        self.hooks.on_stop();
    }
}

impl Drop for CoreRunning {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs `step` for each item until the channel closes.
fn forward<T: Send + 'static>(
    receiver: Receiver<T>,
    mut step: impl FnMut(T) + Send + 'static,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while let Ok(item) = receiver.recv() {
            step(item);
        }
    })
}

/// Calls `step` every `every` until `stop` is triggered.
fn every(
    stop: Arc<StopSignal>,
    every: Duration,
    mut step: impl FnMut() + Send + 'static,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.is_stopped() {
            step();
            if stop.wait_timeout(every) {
                return;
            }
        }
    })
}

/// Starts the generic daemon on background threads with the given [`DaemonHooks`].
///
/// All fallible initialization (watcher creation, script server bind, [`DaemonHooks::on_start`])
/// completes before spawning background threads so a startup error never leaks live threads.
pub fn start_core(
    config: Config,
    options: CoreOptions,
    hooks: Arc<dyn DaemonHooks>,
) -> io::Result<CoreRunning> {
    let fswatch = Arc::new(Fswatch::new().map_err(io::Error::other)?);
    let stop = Arc::new(StopSignal::new());
    let (inputs, input_rx) = mpsc::channel::<Input>();
    let (app_tx, events) = mpsc::channel();
    let (daemon_tx, daemon_rx) = mpsc::channel();
    let (fs_tx, fs_rx) = mpsc::channel::<FsEvent>();
    let (fs_err_tx, fs_err_rx) = mpsc::channel::<FsError>();
    let mut threads = Vec::new();
    let tracking = Arc::new(Mutex::new(Tracking::default()));

    let daws = config.registry.all().to_vec();
    let registry = config.registry.clone();
    let clock = config.clock.clone();
    let home = config.home.clone();
    let repos_file = config.repos_file.clone();

    // Complete all fallible initialization before spawning background threads so a startup error
    // never leaks live threads.
    let script = match &options.script_folder {
        Some(folder) => {
            let (script_tx, script_rx) = mpsc::channel::<(u64, ScriptEvent)>();
            let server = ScriptServer::start_tagged(folder, &options.app_version, script_tx)?;
            Some((server, script_rx))
        }
        None => None,
    };

    let hook_ctx = HookContext {
        registry: registry.clone(),
        home: home.clone(),
        repos_file: repos_file.clone(),
        clock: clock.clone(),
        fswatch: fswatch.clone(),
        events: app_tx.clone(),
    };
    hooks.on_start(&hook_ctx)?;

    let link = Arc::new(Mutex::new(Link::default()));
    let wiring = RemoteWiring {
        registry,
        clock,
        events: app_tx.clone(),
        tracking: tracking.clone(),
        queue: options.queue,
        held: Mutex::new(BTreeSet::new()),
        link: link.clone(),
    };
    let initial_queue = options.remote.map(|remote| wiring.build(remote));

    let fs_err_sub = fswatch.on_error(fs_err_tx);
    let mut daemon = Daemon::with_hooks(config, daemon_tx, hooks.clone())
        .with_heartbeat_interval_ms(options.heartbeat_interval_ms);
    daemon.watch(fswatch.clone(), fs_tx);

    let worker = thread::spawn(move || {
        daemon.launch();
        while let Ok(input) = input_rx.recv() {
            if matches!(input, Input::Stop) {
                break;
            }
            daemon.on_event(input);
        }
    });
    {
        let inputs = inputs.clone();
        threads.push(forward(fs_rx, move |event| {
            let _ = inputs.send(Input::Fs(event));
        }));
    }
    {
        let inputs = inputs.clone();
        threads.push(forward(fs_err_rx, move |error| {
            let _ = inputs.send(Input::FsError(error));
        }));
    }
    {
        let inputs = inputs.clone();
        threads.push(every(stop.clone(), options.tick, move || {
            let _ = inputs.send(Input::Tick);
        }));
    }
    {
        let inputs = inputs.clone();
        threads.push(every(stop.clone(), options.poll, move || {
            for daw in &daws {
                if let Ok(state) = daw.log_open_set(&home) {
                    let _ = inputs.send(Input::DawLogPolled {
                        daw_id: daw.id().to_string(),
                        state,
                    });
                }
            }
            let _ = inputs.send(Input::WindowsPolled(title::windows()));
        }));
    }
    let script = script.map(|(server, script_rx)| {
        let inputs = inputs.clone();
        threads.push(forward(script_rx, move |(conn_id, event)| {
            let _ = inputs.send(Input::ScriptConn { conn_id, event });
        }));
        server
    });
    {
        let router = Router { link, tracking };
        threads.push(forward(daemon_rx, move |event| {
            router.route(&event);
            let _ = app_tx.send(event);
        }));
    }
    Ok(CoreRunning {
        inputs,
        events: Some(events),
        fswatch,
        stop,
        worker: Some(worker),
        threads,
        remote: Arc::new(RemoteLifecycle {
            lifecycle: Mutex::new(()),
            queue: Mutex::new(initial_queue),
            wiring,
        }),
        hooks,
        stopped: false,
        fs_err_sub: Some(fs_err_sub),
        script,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use dit_core::Registry;

    use crate::hooks::NoopHooks;
    use crate::test_support::FakeClock;

    use super::*;

    #[test]
    fn start_failure_in_script_server_leaks_no_background_threads() {
        let dir = tempfile::tempdir().unwrap();
        // Put a regular file at `script_folder` so `ScriptServer::start_tagged` fails cleanly.
        let blocking_file = dir.path().join("not-a-dir");
        fs::write(&blocking_file, b"file").unwrap();

        let clock = Arc::new(FakeClock::default());
        let config = Config {
            registry: Registry::new(Vec::new()).unwrap(),
            repos_file: dir.path().join("repos.toml"),
            home: dir.path().to_path_buf(),
            clock: clock.clone(),
            lock_wait: Duration::from_millis(50),
        };
        let options = CoreOptions {
            script_folder: Some(blocking_file),
            ..CoreOptions::default()
        };

        let result = start_core(config, options, Arc::new(NoopHooks));
        assert!(result.is_err(), "expected ScriptServer startup failure");
        assert_eq!(
            Arc::strong_count(&clock),
            1,
            "failed start_core must not leak background threads holding Config/Clock"
        );
    }

    #[test]
    fn start_failure_in_hook_on_start_leaks_no_background_threads() {
        struct FailingHooks;
        impl DaemonHooks for FailingHooks {
            fn on_start(&self, _ctx: &HookContext) -> io::Result<()> {
                Err(io::Error::other("hook init failed"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::default());
        let config = Config {
            registry: Registry::new(Vec::new()).unwrap(),
            repos_file: dir.path().join("repos.toml"),
            home: dir.path().to_path_buf(),
            clock: clock.clone(),
            lock_wait: Duration::from_millis(50),
        };

        let result = start_core(config, CoreOptions::default(), Arc::new(FailingHooks));
        assert!(result.is_err(), "expected hook on_start failure");
        assert_eq!(
            Arc::strong_count(&clock),
            1,
            "failed hook on_start must not leak background threads holding Config/Clock"
        );
    }

    #[test]
    fn start_core_calls_on_start_and_on_stop_around_lifecycle() {
        struct LifecycleHooks {
            started: AtomicBool,
            stopped: AtomicBool,
        }
        impl DaemonHooks for LifecycleHooks {
            fn on_start(&self, _ctx: &HookContext) -> io::Result<()> {
                self.started.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn on_stop(&self) {
                self.stopped.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::default());
        let hooks = Arc::new(LifecycleHooks {
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        let config = Config {
            registry: Registry::new(Vec::new()).unwrap(),
            repos_file: dir.path().join("repos.toml"),
            home: dir.path().to_path_buf(),
            clock,
            lock_wait: Duration::from_millis(50),
        };
        let running = start_core(
            config,
            CoreOptions {
                tick: Duration::from_millis(200),
                poll: Duration::from_secs(3600),
                ..CoreOptions::default()
            },
            hooks.clone(),
        )
        .unwrap();
        assert!(hooks.started.load(Ordering::SeqCst));
        assert!(!hooks.stopped.load(Ordering::SeqCst));
        running.stop();
        assert!(hooks.stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn idle_core_blocks_without_polling_and_stops_quickly_with_open_script_client() {
        use std::io::Write;
        use std::net::{Ipv4Addr, TcpStream};
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        use dit_core::remote::test_support::{MockServer, Reply, remote_to};

        use crate::SystemClock;

        struct CountingClock {
            calls: AtomicUsize,
        }

        impl Clock for CountingClock {
            fn now_ms(&self) -> i64 {
                self.calls.fetch_add(1, Ordering::SeqCst);
                SystemClock.now_ms()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let script_dir = dir.path().join("script");
        let server = MockServer::route(|_| Reply::json(200, "{}".to_string()));
        let clock = Arc::new(CountingClock {
            calls: AtomicUsize::new(0),
        });
        let config = Config {
            registry: Registry::new(Vec::new()).unwrap(),
            repos_file: dir.path().join("repos.toml"),
            home: dir.path().to_path_buf(),
            clock: clock.clone(),
            lock_wait: Duration::from_millis(50),
        };
        let running = start_core(
            config,
            CoreOptions {
                script_folder: Some(script_dir.clone()),
                app_version: "1.0.0".to_string(),
                tick: Duration::from_secs(60),
                poll: Duration::from_secs(60),
                remote: Some(Arc::new(remote_to(&server))),
                ..CoreOptions::default()
            },
            Arc::new(NoopHooks),
        )
        .unwrap();

        // Wait for startup launch to settle.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match running.events().recv_timeout(left) {
                Ok(DaemonEvent::Launched) => break,
                Ok(_) => {}
                Err(error) => panic!("expected Launched event: {error}"),
            }
        }

        // Open a DAW script TCP connection and complete the hello handshake so the server holds an
        // active client reader thread across shutdown.
        let port_file = fs::read_to_string(script_dir.join("port")).unwrap();
        let (port, nonce) = port_file.split_once('\n').unwrap();
        let port: u16 = port.parse().unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        writeln!(
            client,
            r#"{{"type":"hello","nonce":"{nonce}","live":"12.4.6","script":"1"}}"#
        )
        .unwrap();

        // Let the initial script handshake settle, then verify Queue and helper threads stay idle.
        thread::sleep(Duration::from_millis(100));
        let calls_before = clock.calls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(450));
        let calls_after = clock.calls.load(Ordering::SeqCst);
        assert_eq!(
            calls_after - calls_before,
            0,
            "idle Queue and helper threads must not poll the clock while idle"
        );

        let started_stop = Instant::now();
        running.stop();
        let elapsed = started_stop.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "stop() with 60s intervals and open script client took {elapsed:?}"
        );
        drop(client);
    }
}
