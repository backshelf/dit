//! Headless `ditd` daemon configuration, CLI arguments, IPC server handler, and main loop.
//!
//! Runs the generic [`crate::runner::start_core`] daemon with [`NoopHooks`] — watching configured
//! projects, running launch catch-up, recording saves, segments, and checkpoints, optionally
//! running the generic push queue, and serving the local `dit-ipc` socket — with no window, no
//! tray bar, and no host-specific heartbeat or render engine.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use clap::Parser;
use dit_core::remote::{self, Remote, RemoteError, UserConfig};
use dit_core::{Registry, Repo, RepoList};
use dit_ipc::{Done, Handler, Run, Server};
use serde::Serialize;

use crate::daemon::Config;
use crate::event::{DaemonEvent, Input, OpenSetInfo};
use crate::hooks::{DEFAULT_HEARTBEAT_INTERVAL_MS, NoopHooks};
use crate::queue::{Phase, QueueOptions};
use crate::runner::{CoreOptions, start_core};
use crate::{Clock, SystemClock};

/// Command-line flags for the headless `ditd` daemon.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "ditd",
    version,
    about = "Headless dit DAW version-control daemon (watcher, catch-up, checkpoints, segments, push queue, IPC)"
)]
pub struct Cli {
    /// Directory containing config.toml, repos.toml, and dit.sock (overrides DIT_CONFIG_DIR / platform default).
    #[arg(long, value_name = "DIR")]
    pub config_dir: Option<PathBuf>,

    /// Explicit path to repos.toml (overrides --config-dir).
    #[arg(long, value_name = "PATH")]
    pub repos_file: Option<PathBuf>,

    /// Explicit path to config.toml (overrides --config-dir).
    #[arg(long, value_name = "PATH")]
    pub config_file: Option<PathBuf>,

    /// Explicit path to the local IPC socket (overrides --config-dir).
    #[arg(long, value_name = "PATH", conflicts_with = "no_ipc")]
    pub socket: Option<PathBuf>,

    /// Run without binding a local IPC socket.
    #[arg(long)]
    pub no_ipc: bool,

    /// User home directory used for DAW log and script discovery (defaults to OS home or DIT_HOME).
    #[arg(long, value_name = "DIR")]
    pub home: Option<PathBuf>,

    /// Register and watch an additional DAW project folder on startup (repeatable).
    #[arg(long = "watch", value_name = "DIR", action = clap::ArgAction::Append)]
    pub watch: Vec<PathBuf>,

    /// Folder for the DAW live script port file (auto-discovered when omitted unless --no-script).
    #[arg(long, value_name = "DIR", conflicts_with = "no_script")]
    pub script_folder: Option<PathBuf>,

    /// Disable the DAW live script TCP listener.
    #[arg(long)]
    pub no_script: bool,

    /// Daemon tick interval in milliseconds.
    #[arg(long, default_value_t = 1_000, value_name = "MS")]
    pub tick_ms: u64,

    /// DAW log and window poll interval in milliseconds.
    #[arg(long, default_value_t = 5_000, value_name = "MS")]
    pub poll_ms: u64,

    /// Repo advisory lock wait timeout in milliseconds.
    #[arg(long, default_value_t = 2_000, value_name = "MS")]
    pub lock_wait_ms: u64,

    /// Push queue debounce delay in milliseconds.
    #[arg(long, default_value_t = 1_000, value_name = "MS")]
    pub push_debounce_ms: i64,

    /// Disable remote pushing even if credentials are configured (local-only mode).
    #[arg(long)]
    pub no_push: bool,

    /// Run startup catch-up across all configured repos, then exit cleanly.
    #[arg(long)]
    pub once: bool,

    /// Log daemon lifecycle events to stderr.
    #[arg(short, long)]
    pub verbose: bool,
}

/// Validated, resolved runtime configuration for [`run_resolved`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub home: PathBuf,
    pub config_file: PathBuf,
    pub repos_file: PathBuf,
    pub socket: Option<PathBuf>,
    pub script_folder: Option<PathBuf>,
    pub watch: Vec<PathBuf>,
    pub tick: Duration,
    pub poll: Duration,
    pub lock_wait: Duration,
    pub push_debounce_ms: i64,
    pub no_push: bool,
    pub once: bool,
    pub verbose: bool,
}

fn default_home_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DIT_HOME").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::home_dir()
}

fn default_script_folder(registry: &Registry, home: &Path) -> Option<PathBuf> {
    registry
        .all()
        .iter()
        .find_map(|daw| daw.script_kit(home).map(|kit| kit.folder))
}

impl Cli {
    /// Resolves defaults and validates flag values against `registry`.
    pub fn resolve(&self, registry: &Registry) -> Result<ResolvedConfig, String> {
        if self.tick_ms == 0 {
            return Err("--tick-ms must be greater than 0".to_string());
        }
        if self.poll_ms == 0 {
            return Err("--poll-ms must be greater than 0".to_string());
        }
        if self.push_debounce_ms < 0 {
            return Err("--push-debounce-ms must be >= 0".to_string());
        }

        let home = match &self.home {
            Some(home) => home.clone(),
            None => default_home_dir().ok_or_else(|| {
                "could not determine home directory; pass --home <DIR>".to_string()
            })?,
        };

        let config_dir = self.config_dir.clone().or_else(|| {
            std::env::var_os("DIT_CONFIG_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
        });

        let config_file = match (&self.config_file, &config_dir) {
            (Some(path), _) => path.clone(),
            (None, Some(dir)) => dir.join("config.toml"),
            (None, None) => UserConfig::default_path().map_err(|e| e.to_string())?,
        };

        let repos_file = match (&self.repos_file, &config_dir) {
            (Some(path), _) => path.clone(),
            (None, Some(dir)) => dir.join("repos.toml"),
            (None, None) => RepoList::default_path().map_err(|e| e.to_string())?,
        };

        let socket = if self.no_ipc {
            None
        } else {
            match (&self.socket, &config_dir) {
                (Some(path), _) => Some(path.clone()),
                (None, Some(dir)) => Some(dir.join("dit.sock")),
                (None, None) => Some(dit_ipc::default_path().ok_or_else(|| {
                    "could not determine default IPC socket path; pass --socket or --no-ipc"
                        .to_string()
                })?),
            }
        };

        let script_folder = if self.no_script {
            None
        } else if let Some(folder) = &self.script_folder {
            Some(folder.clone())
        } else {
            default_script_folder(registry, &home)
        };

        Ok(ResolvedConfig {
            home,
            config_file,
            repos_file,
            socket,
            script_folder,
            watch: self.watch.clone(),
            tick: Duration::from_millis(self.tick_ms),
            poll: Duration::from_millis(self.poll_ms),
            lock_wait: Duration::from_millis(self.lock_wait_ms),
            push_debounce_ms: self.push_debounce_ms,
            no_push: self.no_push,
            once: self.once,
            verbose: self.verbose,
        })
    }
}

/// Live summary of the headless daemon returned by `daemon status` over IPC.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusSnapshot {
    pub launched: bool,
    pub live_running: bool,
    pub remote_attached: bool,
    pub tracked_repos: Vec<String>,
    pub open_set: Option<String>,
}

#[derive(Default)]
struct HeadlessState {
    launched: bool,
    live_running: bool,
    remote_attached: bool,
    tracked_repos: BTreeSet<PathBuf>,
    open_set: Option<OpenSetInfo>,
}

impl HeadlessState {
    fn snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            launched: self.launched,
            live_running: self.live_running,
            remote_attached: self.remote_attached,
            tracked_repos: self
                .tracked_repos
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            open_set: self
                .open_set
                .as_ref()
                .map(|info| info.path.display().to_string()),
        }
    }
}

enum HeadlessMessage {
    DaemonEvent(DaemonEvent),
    IpcInput(Input),
    Push(PathBuf, Phase),
    Shutdown,
    DaemonDisconnected,
}

/// Cloneable trigger that wakes the headless daemon main loop immediately on shutdown.
#[derive(Clone, Default)]
pub struct ShutdownHandle {
    inner: Arc<ShutdownInner>,
}

#[derive(Default)]
struct ShutdownInner {
    triggered: AtomicBool,
    waker: Mutex<Option<Sender<HeadlessMessage>>>,
}

impl ShutdownHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests graceful shutdown and wakes the headless main loop immediately.
    pub fn trigger(&self) {
        self.inner.triggered.store(true, Ordering::SeqCst);
        if let Some(tx) = self
            .inner
            .waker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = tx.send(HeadlessMessage::Shutdown);
        }
    }

    pub fn is_triggered(&self) -> bool {
        self.inner.triggered.load(Ordering::SeqCst)
    }

    fn attach(&self, tx: Sender<HeadlessMessage>) {
        let mut waker = self.inner.waker.lock().unwrap_or_else(|p| p.into_inner());
        *waker = Some(tx.clone());
        if self.inner.triggered.load(Ordering::SeqCst) {
            let _ = tx.send(HeadlessMessage::Shutdown);
        }
    }

    fn detach(&self) {
        *self.inner.waker.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

struct HeadlessIpcHandler {
    state: Arc<Mutex<HeadlessState>>,
    messages: Sender<HeadlessMessage>,
    shutdown: ShutdownHandle,
    legacy_shutdown: Option<Arc<AtomicBool>>,
    registry: Registry,
    repos_file: PathBuf,
}

impl HeadlessIpcHandler {
    fn ok(stdout: String) -> Done {
        Done {
            stdout,
            code: 0,
            refusal: None,
        }
    }

    fn err(message: impl Into<String>) -> Done {
        Done {
            stdout: String::new(),
            code: 1,
            refusal: Some(message.into()),
        }
    }

    fn handle_daemon_cmd(&self, args: &[String], cwd: &Path) -> Done {
        let json = args.iter().any(|arg| arg == "--json");
        let positional: Vec<&str> = args
            .iter()
            .filter(|arg| !arg.starts_with('-'))
            .map(String::as_str)
            .collect();
        match positional.as_slice() {
            ["status"] => {
                let snapshot = self
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .snapshot();
                if json {
                    match serde_json::to_string(&snapshot) {
                        Ok(text) => Self::ok(format!("{text}\n")),
                        Err(error) => Self::err(error.to_string()),
                    }
                } else {
                    let mut out = format!(
                        "ditd: launched={} live={} remote={} repos={}\n",
                        snapshot.launched,
                        snapshot.live_running,
                        snapshot.remote_attached,
                        snapshot.tracked_repos.len()
                    );
                    for repo in &snapshot.tracked_repos {
                        out.push_str(&format!("  {repo}\n"));
                    }
                    if let Some(open) = &snapshot.open_set {
                        out.push_str(&format!("open: {open}\n"));
                    }
                    Self::ok(out)
                }
            }
            ["add", rest @ ..] => {
                let target = rest
                    .first()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| cwd.into());
                let canonical = target.canonicalize().unwrap_or(target);
                if let Err(error) = RepoList::update(&self.repos_file, |list| list.add(&canonical))
                {
                    return Self::err(error.to_string());
                }
                let _ = self
                    .messages
                    .send(HeadlessMessage::IpcInput(Input::AddRepo(canonical.clone())));
                Self::ok(format!("Watching {}\n", canonical.display()))
            }
            ["push", rest @ ..] => {
                let target = rest
                    .first()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| cwd.into());
                let canonical = target.canonicalize().unwrap_or(target);
                let _ = self
                    .messages
                    .send(HeadlessMessage::Push(canonical.clone(), Phase::Commits));
                Self::ok(format!("Queued push for {}\n", canonical.display()))
            }
            ["stop"] => {
                if let Some(flag) = &self.legacy_shutdown {
                    flag.store(true, Ordering::SeqCst);
                }
                self.shutdown.trigger();
                Self::ok("Stopping ditd.\n".to_string())
            }
            _ => Self::err(
                "Unknown daemon command. Supported: daemon status [--json], daemon add [PATH], \
                 daemon push [PATH], daemon stop.",
            ),
        }
    }

    fn handle_init(&self, cwd: &Path) -> Done {
        let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let Some(daw) = self.registry.for_project_folder(&canonical) else {
            return Self::err(format!(
                "{} is not a project folder of a DAW dit knows.",
                canonical.display()
            ));
        };
        if let Err(error) = Repo::init(&canonical, daw) {
            return Self::err(error.to_string());
        }
        if let Err(error) = RepoList::update(&self.repos_file, |list| list.add(&canonical)) {
            return Self::err(error.to_string());
        }
        let _ = self
            .messages
            .send(HeadlessMessage::IpcInput(Input::AddRepo(canonical.clone())));
        Self::ok(format!("Initialised {}\n", canonical.display()))
    }
}

impl Handler for HeadlessIpcHandler {
    fn run(&self, run: Run, _stderr: &mut dyn Write) -> Done {
        match run.argv.first().map(String::as_str) {
            Some("daemon") => self.handle_daemon_cmd(&run.argv[1..], &run.cwd),
            Some("init") => self.handle_init(&run.cwd),
            Some(other) => Self::err(format!(
                "ditd (headless daemon) does not execute '{other}' over IPC. \
                 Supported IPC commands: daemon status, daemon add, daemon push, daemon stop, init."
            )),
            None => Self::err("Empty IPC command."),
        }
    }

    fn show_panel(&self) {
        // Headless daemon has no window or menu bar.
    }
}

/// Attempts to open a stored remote from `config_file` without touching the system keyring when
/// no instance is configured.
fn open_stored_remote(config_file: &Path) -> Result<Option<Arc<Remote>>, RemoteError> {
    let mut config = UserConfig::load(config_file)?;
    if config.instance.is_none() {
        return Ok(None);
    }
    config.machine_id = Some(remote::machine_id_at(config_file)?);
    let tokens = remote::system_tokens()?;
    Ok(Some(Arc::new(Remote::open(&config, tokens.as_ref())?)))
}

/// Runs the headless `ditd` daemon with default DAW registry and [`SystemClock`] until `shutdown`
/// is set (or launch finishes when `--once` is passed).
pub fn run(cli: Cli, shutdown: Arc<AtomicBool>) -> Result<(), String> {
    let registry = dit_daws::registry();
    let resolved = cli.resolve(&registry)?;
    run_resolved(resolved, registry, Arc::new(SystemClock), shutdown)
}

/// Runs the headless `ditd` daemon with default DAW registry, [`SystemClock`], and a blocking
/// [`ShutdownHandle`] that wakes the main loop immediately on shutdown.
pub fn run_with_shutdown(cli: Cli, shutdown: ShutdownHandle) -> Result<(), String> {
    let registry = dit_daws::registry();
    let resolved = cli.resolve(&registry)?;
    run_resolved_with_shutdown(resolved, registry, Arc::new(SystemClock), shutdown)
}

/// Runs the headless `ditd` daemon with an explicit [`ResolvedConfig`], [`Registry`], and [`Clock`].
pub fn run_resolved(
    resolved: ResolvedConfig,
    registry: Registry,
    clock: Arc<dyn Clock>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let handle = ShutdownHandle::new();
    if shutdown.load(Ordering::SeqCst) {
        handle.trigger();
    }
    run_resolved_inner(resolved, registry, clock, handle, Some(shutdown))
}

/// Runs the headless `ditd` daemon with an explicit [`ResolvedConfig`], [`Registry`], [`Clock`],
/// and [`ShutdownHandle`].
pub fn run_resolved_with_shutdown(
    resolved: ResolvedConfig,
    registry: Registry,
    clock: Arc<dyn Clock>,
    shutdown: ShutdownHandle,
) -> Result<(), String> {
    run_resolved_inner(resolved, registry, clock, shutdown, None)
}

fn run_resolved_inner(
    resolved: ResolvedConfig,
    registry: Registry,
    clock: Arc<dyn Clock>,
    shutdown: ShutdownHandle,
    legacy_shutdown: Option<Arc<AtomicBool>>,
) -> Result<(), String> {
    if !resolved.watch.is_empty() {
        RepoList::update(&resolved.repos_file, |list| {
            list.bootstrapped = true;
            for folder in &resolved.watch {
                let canonical = folder.canonicalize().unwrap_or_else(|_| folder.clone());
                list.add(&canonical);
            }
        })
        .map_err(|error| {
            format!(
                "failed to update {}: {error}",
                resolved.repos_file.display()
            )
        })?;
    }

    let remote = if resolved.no_push {
        None
    } else {
        match open_stored_remote(&resolved.config_file) {
            Ok(remote) => remote,
            Err(error) => {
                eprintln!("ditd: remote push disabled ({error}); continuing in local-only mode");
                None
            }
        }
    };

    let ipc_server = match &resolved.socket {
        Some(socket_path) => match Server::claim(socket_path) {
            Ok(Some(server)) => Some(server),
            Ok(None) => {
                return Err(format!(
                    "another dit daemon or app is already listening on {}",
                    socket_path.display()
                ));
            }
            Err(error) => {
                return Err(format!(
                    "failed to bind IPC socket {}: {error}",
                    socket_path.display()
                ));
            }
        },
        None => None,
    };

    let remote_attached = remote.is_some();
    let config = Config {
        registry: registry.clone(),
        home: resolved.home.clone(),
        repos_file: resolved.repos_file.clone(),
        clock,
        lock_wait: resolved.lock_wait,
    };
    let core_options = CoreOptions {
        script_folder: resolved.script_folder.clone(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        tick: resolved.tick,
        poll: resolved.poll,
        heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
        remote,
        queue: QueueOptions {
            debounce_ms: resolved.push_debounce_ms,
        },
    };

    let mut running = start_core(config, core_options, Arc::new(NoopHooks))
        .map_err(|error| format!("failed to start daemon: {error}"))?;

    let state = Arc::new(Mutex::new(HeadlessState {
        remote_attached,
        ..HeadlessState::default()
    }));

    let (msg_tx, msg_rx) = mpsc::channel::<HeadlessMessage>();
    shutdown.attach(msg_tx.clone());

    let core_events = running.take_events().expect("fresh CoreRunning");
    let event_bridge = {
        let msg_tx = msg_tx.clone();
        thread::spawn(move || {
            while let Ok(event) = core_events.recv() {
                if msg_tx.send(HeadlessMessage::DaemonEvent(event)).is_err() {
                    return;
                }
            }
            let _ = msg_tx.send(HeadlessMessage::DaemonDisconnected);
        })
    };

    let _serving = ipc_server.map(|server| {
        let handler = Arc::new(HeadlessIpcHandler {
            state: state.clone(),
            messages: msg_tx.clone(),
            shutdown: shutdown.clone(),
            legacy_shutdown: legacy_shutdown.clone(),
            registry,
            repos_file: resolved.repos_file.clone(),
        });
        server.serve(handler)
    });

    if resolved.verbose {
        eprintln!(
            "ditd: started (repos={}, ipc={}, remote={})",
            resolved.repos_file.display(),
            resolved
                .socket
                .as_ref()
                .map_or_else(|| "disabled".to_string(), |p| p.display().to_string()),
            remote_attached
        );
    }

    while !shutdown.is_triggered()
        && !legacy_shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    {
        match msg_rx.recv() {
            Ok(HeadlessMessage::IpcInput(input)) => running.send(input),
            Ok(HeadlessMessage::Push(repo, phase)) => running.push(&repo, phase),
            Ok(HeadlessMessage::DaemonEvent(event)) => {
                if resolved.verbose {
                    log_event(&event);
                }
                let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
                let launched_now = match &event {
                    DaemonEvent::RepoTracked { repo } => {
                        guard.tracked_repos.insert(repo.clone());
                        false
                    }
                    DaemonEvent::RepoUnreachable { repo, .. } => {
                        guard.tracked_repos.remove(repo);
                        false
                    }
                    DaemonEvent::OpenSet(open) => {
                        guard.open_set = open.clone();
                        false
                    }
                    DaemonEvent::LiveRunning(live) => {
                        guard.live_running = *live;
                        false
                    }
                    DaemonEvent::Launched => {
                        guard.launched = true;
                        true
                    }
                    _ => false,
                };
                drop(guard);
                if launched_now && resolved.once {
                    break;
                }
            }
            Ok(HeadlessMessage::Shutdown | HeadlessMessage::DaemonDisconnected) | Err(_) => break,
        }
    }

    shutdown.detach();
    drop(_serving);
    running.stop();
    let _ = event_bridge.join();
    if resolved.verbose {
        eprintln!("ditd: stopped");
    }
    Ok(())
}

fn log_event(event: &DaemonEvent) {
    match event {
        DaemonEvent::Launched => eprintln!("ditd: launch catch-up complete"),
        DaemonEvent::RepoTracked { repo } => eprintln!("ditd: tracking {}", repo.display()),
        DaemonEvent::RepoUnreachable { repo, message } => {
            eprintln!("ditd: unreachable {}: {message}", repo.display());
        }
        DaemonEvent::SaveRecorded {
            repo,
            file,
            save,
            origin,
            ..
        } => {
            eprintln!(
                "ditd: save {save} ({origin:?}) in {}/{file}",
                repo.display()
            );
        }
        DaemonEvent::Committed {
            repo,
            branch,
            commit,
            message,
            ..
        } => {
            eprintln!(
                "ditd: checkpoint {commit} on {branch} in {}: {message}",
                repo.display()
            );
        }
        DaemonEvent::OpenSet(Some(info)) => {
            eprintln!("ditd: open set {} ({:?})", info.path.display(), info.signal);
        }
        DaemonEvent::OpenSet(None) => eprintln!("ditd: open set closed"),
        DaemonEvent::RepoError { repo, message } => {
            eprintln!("ditd: error in {}: {message}", repo.display());
        }
        DaemonEvent::Push(push_event) => eprintln!("ditd: push {push_event:?}"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_defaults_and_overrides() {
        let cli = Cli::try_parse_from([
            "ditd",
            "--config-dir",
            "/tmp/dit-cfg",
            "--home",
            "/tmp/dit-home",
            "--watch",
            "/music/A Project",
            "--watch",
            "/music/B Project",
            "--no-script",
            "--no-push",
            "--once",
            "--tick-ms",
            "250",
            "--poll-ms",
            "1500",
            "--lock-wait-ms",
            "500",
            "--push-debounce-ms",
            "0",
            "-v",
        ])
        .unwrap();

        let registry = Registry::new(Vec::new()).unwrap();
        let resolved = cli.resolve(&registry).unwrap();
        assert_eq!(resolved.home, PathBuf::from("/tmp/dit-home"));
        assert_eq!(
            resolved.config_file,
            PathBuf::from("/tmp/dit-cfg/config.toml")
        );
        assert_eq!(
            resolved.repos_file,
            PathBuf::from("/tmp/dit-cfg/repos.toml")
        );
        assert_eq!(
            resolved.socket,
            Some(PathBuf::from("/tmp/dit-cfg/dit.sock"))
        );
        assert_eq!(resolved.script_folder, None);
        assert_eq!(
            resolved.watch,
            vec![
                PathBuf::from("/music/A Project"),
                PathBuf::from("/music/B Project")
            ]
        );
        assert_eq!(resolved.tick, Duration::from_millis(250));
        assert_eq!(resolved.poll, Duration::from_millis(1500));
        assert_eq!(resolved.lock_wait, Duration::from_millis(500));
        assert_eq!(resolved.push_debounce_ms, 0);
        assert!(resolved.no_push);
        assert!(resolved.once);
        assert!(resolved.verbose);
    }

    #[test]
    fn cli_rejects_zero_intervals_and_conflicting_flags() {
        let registry = Registry::new(Vec::new()).unwrap();

        let zero_tick = Cli::try_parse_from(["ditd", "--tick-ms", "0", "--home", "/tmp"]).unwrap();
        assert!(zero_tick.resolve(&registry).is_err());

        let zero_poll = Cli::try_parse_from(["ditd", "--poll-ms", "0", "--home", "/tmp"]).unwrap();
        assert!(zero_poll.resolve(&registry).is_err());

        // --no-ipc conflicts with --socket
        assert!(Cli::try_parse_from(["ditd", "--no-ipc", "--socket", "/tmp/a.sock"]).is_err());
        // --no-script conflicts with --script-folder
        assert!(Cli::try_parse_from(["ditd", "--no-script", "--script-folder", "/tmp/s"]).is_err());
    }

    #[test]
    fn cli_no_ipc_sets_socket_to_none() {
        let cli = Cli::try_parse_from([
            "ditd",
            "--config-dir",
            "/tmp/dit-cfg",
            "--home",
            "/tmp/dit-home",
            "--no-ipc",
            "--no-script",
        ])
        .unwrap();
        let registry = Registry::new(Vec::new()).unwrap();
        let resolved = cli.resolve(&registry).unwrap();
        assert_eq!(resolved.socket, None);
    }
}
