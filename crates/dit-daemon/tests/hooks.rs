//! Integration tests verifying [`DaemonHooks`] dispatch without any Projammr modules
//! (`beat`, `renders`, `bar`, or `backfill::hub`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use dit_core::{LogState, Registry, Repo, RepoList, Signal};
use dit_daemon::event::{DaemonEvent, Input, OpenSetInfo, Origin};
use dit_daemon::fswatch::FsEvent;
use dit_daemon::script::{ScriptEvent, ScriptMessage};
use dit_daemon::{
    Clock, CommitEvent, Config, CoreOptions, Daemon, DaemonHooks, HeartbeatTick, HookContext,
    NoopHooks, RenderFound, SaveEvent, start_core,
};
use dit_daw_ableton::Ableton;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../dit-daw-ableton/fixtures/Contract Fixtures Project"
);
const SET_A: &str = "Empty Set.als";
const SET_B: &str = "Arranged Set.als";
const T0: i64 = 1_700_000_000_000;

#[derive(Clone, Default)]
struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn at(ms: i64) -> Self {
        TestClock(Arc::new(AtomicI64::new(ms)))
    }
    fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
    fn advance(&self, delta_ms: i64) -> i64 {
        self.0.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Default)]
struct Recorded {
    started: usize,
    stopped: usize,
    tracked: Vec<PathBuf>,
    unreachable: Vec<(PathBuf, String)>,
    saves: Vec<SaveEvent>,
    commits: Vec<CommitEvent>,
    opened: Vec<OpenSetInfo>,
    closed: Vec<OpenSetInfo>,
    renders: Vec<RenderFound>,
    heartbeats: Vec<HeartbeatTick>,
}

#[derive(Default)]
struct SpyHooks {
    recorded: Mutex<Recorded>,
}

impl SpyHooks {
    fn snapshot<T>(&self, f: impl FnOnce(&Recorded) -> T) -> T {
        let guard = self.recorded.lock().unwrap();
        f(&guard)
    }
}

impl DaemonHooks for SpyHooks {
    fn on_start(&self, _ctx: &HookContext) -> io::Result<()> {
        self.recorded.lock().unwrap().started += 1;
        Ok(())
    }

    fn on_stop(&self) {
        self.recorded.lock().unwrap().stopped += 1;
    }

    fn on_repo_tracked(&self, repo: &Path) {
        self.recorded
            .lock()
            .unwrap()
            .tracked
            .push(repo.to_path_buf());
    }

    fn on_repo_unreachable(&self, repo: &Path, message: &str) {
        self.recorded
            .lock()
            .unwrap()
            .unreachable
            .push((repo.to_path_buf(), message.to_string()));
    }

    fn on_save_recorded(&self, event: &SaveEvent) {
        self.recorded.lock().unwrap().saves.push(event.clone());
    }

    fn on_committed(&self, event: &CommitEvent) {
        self.recorded.lock().unwrap().commits.push(event.clone());
    }

    fn on_set_opened(&self, info: &OpenSetInfo) {
        self.recorded.lock().unwrap().opened.push(info.clone());
    }

    fn on_set_closed(&self, info: &OpenSetInfo) {
        self.recorded.lock().unwrap().closed.push(info.clone());
    }

    fn on_render_found(&self, event: &RenderFound) {
        self.recorded.lock().unwrap().renders.push(event.clone());
    }

    fn on_heartbeat_tick(&self, tick: &HeartbeatTick) {
        self.recorded.lock().unwrap().heartbeats.push(tick.clone());
    }
}

fn copy_fixture(fixture_name: &str, dest: &Path, mtime_ms: i64) {
    fs::copy(Path::new(FIXTURES).join(fixture_name), dest).unwrap();
    let time = UNIX_EPOCH + Duration::from_millis(mtime_ms as u64);
    fs::File::options()
        .write(true)
        .open(dest)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn setup_repo(name: &str) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let dir = base.join(format!("{name} Project"));
    fs::create_dir_all(&dir).unwrap();
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    let repos_file = home.join("repos.toml");
    copy_fixture(SET_A, &dir.join(SET_A), T0);
    Repo::init(&dir, &Ableton).unwrap();
    RepoList::update(&repos_file, |list| {
        list.bootstrapped = true;
        list.add(&dir);
    })
    .unwrap();
    (temp, dir, home, repos_file)
}

fn make_daemon(
    home: PathBuf,
    repos_file: PathBuf,
    clock: TestClock,
    hooks: Arc<dyn DaemonHooks>,
) -> (Daemon, mpsc::Receiver<DaemonEvent>) {
    let (tx, rx) = mpsc::channel();
    let config = Config {
        registry: Registry::new(vec![&Ableton]).unwrap(),
        home,
        repos_file,
        clock: Arc::new(clock),
        lock_wait: Duration::from_millis(50),
    };
    (Daemon::with_hooks(config, tx, hooks), rx)
}

#[test]
fn hooks_receive_tracked_unreachable_and_save_recorded_events() {
    let (_temp, dir, home, repos_file) = setup_repo("HooksSave");
    let missing = home.join("Missing Project");
    RepoList::update(&repos_file, |list| list.add(&missing)).unwrap();

    let clock = TestClock::at(T0);
    let hooks = Arc::new(SpyHooks::default());
    let (mut daemon, _events) = make_daemon(home, repos_file, clock.clone(), hooks.clone());

    daemon.launch();

    hooks.snapshot(|rec| {
        assert_eq!(rec.tracked, vec![dir.clone()]);
        assert_eq!(rec.unreachable.len(), 1);
        assert_eq!(rec.unreachable[0].0, missing);
        // Launch catch-up recorded the initial set.
        assert_eq!(rec.saves.len(), 1);
        assert_eq!(rec.saves[0].repo, dir);
        assert_eq!(rec.saves[0].file, SET_A);
        assert_eq!(rec.saves[0].origin, Origin::CatchUp);
    });

    // Simulate a live edit to the set file and settle it on the fake clock.
    clock.set(T0 + 5_000);
    copy_fixture(SET_B, &dir.join(SET_A), T0 + 5_000);
    daemon.on_event(Input::Fs(FsEvent {
        path: dir.join(SET_A),
        removed: false,
    }));
    // Settle quiet window is 2 s.
    clock.set(T0 + 7_500);
    daemon.on_event(Input::Tick);

    hooks.snapshot(|rec| {
        assert_eq!(rec.saves.len(), 2);
        assert_eq!(rec.saves[1].origin, Origin::Watch);
        assert_eq!(rec.saves[1].file, SET_A);
        assert_ne!(rec.saves[1].save, rec.saves[0].save);
    });
}

#[test]
fn hooks_receive_set_opened_switched_and_closed_without_saves_fallback_noise() {
    let (_temp, dir, home, repos_file) = setup_repo("HooksOpen");
    copy_fixture(SET_B, &dir.join(SET_B), T0 + 100);

    let clock = TestClock::at(T0);
    let hooks = Arc::new(SpyHooks::default());
    let (mut daemon, _events) = make_daemon(home, repos_file, clock.clone(), hooks.clone());

    daemon.launch();
    // Launch reports newest save via `Signal::Saves`, which must NOT fire `on_set_opened`.
    hooks.snapshot(|rec| {
        assert!(
            rec.opened.is_empty(),
            "Signal::Saves fallback must not fire on_set_opened"
        );
        assert!(rec.closed.is_empty());
    });

    // DAW opens SET_A via log signal.
    clock.set(T0 + 1_000);
    daemon.on_event(Input::DawLogPolled {
        daw_id: "ableton".into(),
        state: LogState {
            running: true,
            set: Some(dir.join(SET_A)),
        },
    });
    hooks.snapshot(|rec| {
        assert_eq!(rec.opened.len(), 1);
        assert_eq!(rec.opened[0].path, dir.join(SET_A));
        assert_eq!(rec.opened[0].signal, Signal::Log);
        assert!(rec.closed.is_empty());
    });

    // Upgrading the signal from Log -> Script for the exact same open set must not emit spurious close/open.
    clock.set(T0 + 2_000);
    daemon.on_event(Input::ScriptConn {
        conn_id: 1,
        event: ScriptEvent::Connected {
            live: "12.0".into(),
            script: "1.0".into(),
        },
    });
    daemon.on_event(Input::ScriptConn {
        conn_id: 1,
        event: ScriptEvent::Message(ScriptMessage::Document {
            path: Some(dir.join(SET_A).to_string_lossy().into_owned()),
            at: T0 + 2_000,
        }),
    });
    hooks.snapshot(|rec| {
        assert_eq!(rec.opened.len(), 1);
        assert!(rec.closed.is_empty());
    });

    // Switching to SET_B fires on_set_closed(SET_A) followed by on_set_opened(SET_B).
    clock.set(T0 + 3_000);
    daemon.on_event(Input::ScriptConn {
        conn_id: 1,
        event: ScriptEvent::Message(ScriptMessage::Document {
            path: Some(dir.join(SET_B).to_string_lossy().into_owned()),
            at: T0 + 3_000,
        }),
    });
    hooks.snapshot(|rec| {
        assert_eq!(rec.closed.len(), 1);
        assert_eq!(rec.closed[0].path, dir.join(SET_A));
        assert_eq!(rec.opened.len(), 2);
        assert_eq!(rec.opened[1].path, dir.join(SET_B));
    });

    // Closing the set and quitting DAW fires on_set_closed(SET_B).
    clock.set(T0 + 4_000);
    daemon.on_event(Input::ScriptConn {
        conn_id: 1,
        event: ScriptEvent::Disconnected,
    });
    daemon.on_event(Input::DawLogPolled {
        daw_id: "ableton".into(),
        state: LogState {
            running: false,
            set: None,
        },
    });
    hooks.snapshot(|rec| {
        assert_eq!(rec.closed.len(), 2);
        assert_eq!(rec.closed[1].path, dir.join(SET_B));
        assert_eq!(rec.opened.len(), 2);
    });
}

#[test]
fn hooks_receive_render_found_for_audio_files_and_ignore_excluded_paths() {
    let (_temp, dir, home, repos_file) = setup_repo("HooksRender");
    let clock = TestClock::at(T0);
    let hooks = Arc::new(SpyHooks::default());
    let (mut daemon, _events) = make_daemon(home.clone(), repos_file, clock.clone(), hooks.clone());
    daemon.launch();

    let bounce_root = dir.join("Mix.wav");
    let bounce_sub = dir.join("Bounces").join("Master.mp3");
    let managed_sample = dir.join("Samples").join("Kick.wav");
    let backup_audio = dir.join("Backup").join("Old.wav");
    let stem_audio = dir.join("Bounces").join("Bass Stem.wav");
    let dot_audio = dir.join("._Mix.wav");
    let deleted_audio = dir.join("Removed.wav");
    let outside_audio = home.join("Desktop").join("ExternalBounce.flac");

    clock.set(T0 + 1_000);
    for (path, removed) in [
        (&bounce_root, false),
        (&bounce_sub, false),
        (&managed_sample, false),
        (&backup_audio, false),
        (&stem_audio, false),
        (&dot_audio, false),
        (&deleted_audio, true),
    ] {
        daemon.on_event(Input::Fs(FsEvent {
            path: path.clone(),
            removed,
        }));
    }

    // Explicit whole-home render candidate input also dispatches to `on_render_found`.
    clock.set(T0 + 2_000);
    daemon.on_event(Input::RenderFound {
        path: outside_audio.clone(),
        repo: None,
    });

    hooks.snapshot(|rec| {
        assert_eq!(rec.renders.len(), 3, "{:?}", rec.renders);
        assert_eq!(
            rec.renders[0],
            RenderFound {
                path: bounce_root,
                repo: Some(dir.clone()),
                at: T0 + 1_000,
            }
        );
        assert_eq!(
            rec.renders[1],
            RenderFound {
                path: bounce_sub,
                repo: Some(dir.clone()),
                at: T0 + 1_000,
            }
        );
        assert_eq!(
            rec.renders[2],
            RenderFound {
                path: outside_audio,
                repo: None,
                at: T0 + 2_000,
            }
        );
    });
}

#[test]
fn hooks_receive_heartbeat_ticks_on_configured_interval() {
    let (_temp, dir, home, repos_file) = setup_repo("HooksBeat");
    let clock = TestClock::at(T0);
    let hooks = Arc::new(SpyHooks::default());
    let (daemon, _events) = make_daemon(home, repos_file, clock.clone(), hooks.clone());
    let mut daemon = daemon.with_heartbeat_interval_ms(10_000);

    daemon.launch();
    daemon.on_event(Input::DawLogPolled {
        daw_id: "ableton".into(),
        state: LogState {
            running: true,
            set: Some(dir.join(SET_A)),
        },
    });

    // First tick fires immediately at T0.
    daemon.on_event(Input::Tick);
    hooks.snapshot(|rec| {
        assert_eq!(rec.heartbeats.len(), 1);
        assert_eq!(rec.heartbeats[0].now_ms, T0);
        assert_eq!(rec.heartbeats[0].tracked_repos, vec![dir.clone()]);
        assert_eq!(
            rec.heartbeats[0].open_set.as_ref().map(|o| &o.path),
            Some(&dir.join(SET_A))
        );
        assert!(rec.heartbeats[0].live_running);
    });

    // Before 10 s elapses, no additional heartbeat fires.
    clock.advance(9_999);
    daemon.on_event(Input::Tick);
    hooks.snapshot(|rec| assert_eq!(rec.heartbeats.len(), 1));

    // At 10 s, the second heartbeat fires.
    clock.advance(1);
    daemon.on_event(Input::Tick);
    hooks.snapshot(|rec| {
        assert_eq!(rec.heartbeats.len(), 2);
        assert_eq!(rec.heartbeats[1].now_ms, T0 + 10_000);
    });
}

#[test]
fn hooks_receive_checkpoint_committed_event() {
    let (_temp, dir, home, repos_file) = setup_repo("HooksCheckpoint");
    let clock = TestClock::at(T0);
    let hooks = Arc::new(SpyHooks::default());
    let (mut daemon, _events) = make_daemon(home, repos_file, clock.clone(), hooks.clone());

    daemon.launch();
    // Make an initial user commit so subsequent saves can reach the 10-save checkpoint threshold.
    let registry = Registry::new(vec![&Ableton]).unwrap();
    let repo = Repo::open(&dir, &registry).unwrap();
    let set_id = repo.sets().unwrap().into_keys().next().unwrap();
    repo.commit(
        &set_id,
        "main",
        "initial",
        "tester",
        dit_core::CommitKind::User,
    )
    .unwrap();

    // Alternate between SET_B and SET_A for 11 watched saves so the final state differs from the
    // initial SET_A commit and passes the 10-save automatic checkpoint threshold.
    for i in 0..11 {
        let fixture = if i % 2 == 0 { SET_B } else { SET_A };
        let t_write = T0 + (i + 1) * 10_000;
        clock.set(t_write);
        copy_fixture(fixture, &dir.join(SET_A), t_write);
        daemon.on_event(Input::Fs(FsEvent {
            path: dir.join(SET_A),
            removed: false,
        }));
        clock.set(t_write + 2_500);
        daemon.on_event(Input::Tick);
    }

    hooks.snapshot(|rec| {
        assert!(
            !rec.commits.is_empty(),
            "expected checkpoint commit hook after 10 saves"
        );
        assert_eq!(rec.commits[0].repo, dir);
        assert_eq!(rec.commits[0].set_id, set_id);
        assert_eq!(rec.commits[0].branch, "main");
        assert_eq!(rec.commits[0].kind, dit_core::CommitKind::Checkpoint);
    });
}

#[test]
fn start_core_runs_with_custom_and_noop_hooks_without_projammr() {
    if std::env::var_os("DIT_SKIP_FS_TESTS").is_some() {
        return;
    }
    let (_temp, dir, home, repos_file) = setup_repo("HooksRunner");
    let hooks = Arc::new(SpyHooks::default());
    let config = Config {
        registry: Registry::new(vec![&Ableton]).unwrap(),
        home: home.clone(),
        repos_file: repos_file.clone(),
        clock: Arc::new(TestClock::at(T0)),
        lock_wait: Duration::from_millis(50),
    };
    let options = CoreOptions {
        tick: Duration::from_millis(50),
        poll: Duration::from_secs(3600),
        heartbeat_interval_ms: 1_000,
        ..CoreOptions::default()
    };
    let Ok(running) = start_core(config, options, hooks.clone()) else {
        eprintln!("skipped: watcher unavailable on this platform");
        return;
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for Launched");
        if matches!(
            running.events().recv_timeout(left),
            Ok(DaemonEvent::Launched)
        ) {
            break;
        }
    }

    hooks.snapshot(|rec| {
        assert_eq!(rec.started, 1);
        assert_eq!(rec.stopped, 0);
        assert_eq!(rec.tracked, vec![dir.clone()]);
        assert_eq!(rec.saves.len(), 1);
    });

    running.stop();
    hooks.snapshot(|rec| assert_eq!(rec.stopped, 1));

    // Also verify `NoopHooks` starts and stops cleanly.
    let noop_config = Config {
        registry: Registry::new(vec![&Ableton]).unwrap(),
        home,
        repos_file,
        clock: Arc::new(TestClock::at(T0)),
        lock_wait: Duration::from_millis(50),
    };
    let noop_running = start_core(
        noop_config,
        CoreOptions {
            tick: Duration::from_millis(100),
            poll: Duration::from_secs(3600),
            ..CoreOptions::default()
        },
        Arc::new(NoopHooks),
    )
    .unwrap();
    noop_running.stop();
}
