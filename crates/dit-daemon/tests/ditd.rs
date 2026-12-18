//! Smoke and integration tests for the headless `ditd` binary: CLI argument parsing, `--once`
//! startup catch-up, local `dit-ipc` socket lifecycle, single-instance lock, and clean shutdown.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dit_core::{Registry, Repo};
use dit_daw_ableton::Ableton;
use dit_ipc::{Client, Env, Run};

const DITD: &str = env!("CARGO_BIN_EXE_ditd");
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../dit-daw-ableton/fixtures/Contract Fixtures Project"
);
const SET_NAME: &str = "Empty Set.als";

fn copy_set(project_dir: &Path) {
    fs::create_dir_all(project_dir).unwrap();
    fs::copy(
        Path::new(FIXTURES).join(SET_NAME),
        project_dir.join(SET_NAME),
    )
    .unwrap();
}

fn wait_for_ipc(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Some(client)) = Client::connect(socket) {
            return client;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ditd IPC socket at {}",
            socket.display()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn ditd_help_and_version_flags_succeed() {
    let help = Command::new(DITD).arg("--help").output().unwrap();
    assert!(help.status.success(), "{help:?}");
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("Headless dit DAW version-control daemon"));
    assert!(stdout.contains("--config-dir"));
    assert!(stdout.contains("--watch"));
    assert!(stdout.contains("--once"));

    let version = Command::new(DITD).arg("--version").output().unwrap();
    assert!(version.status.success(), "{version:?}");
    let version_out = String::from_utf8_lossy(&version.stdout);
    assert!(version_out.contains("ditd"));
}

#[test]
fn ditd_rejects_invalid_cli_flags() {
    let conflict = Command::new(DITD)
        .args(["--no-ipc", "--socket", "/tmp/dit.sock"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());

    let zero_tick = Command::new(DITD)
        .args(["--tick-ms", "0", "--no-ipc", "--no-script", "--no-push"])
        .output()
        .unwrap();
    assert!(!zero_tick.status.success());
    let stderr = String::from_utf8_lossy(&zero_tick.stderr);
    assert!(
        stderr.contains("--tick-ms must be greater than 0"),
        "{stderr}"
    );
}

#[test]
fn ditd_once_runs_catch_up_on_watched_project_and_exits_cleanly() {
    if std::env::var_os("DIT_SKIP_FS_TESTS").is_some() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let cfg = base.join("config");
    let home = base.join("home");
    let project = base.join("Catchup Project");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&home).unwrap();
    copy_set(&project);
    Repo::init(&project, &Ableton).unwrap();

    let output = Command::new(DITD)
        .args([
            "--config-dir",
            &cfg.to_string_lossy(),
            "--home",
            &home.to_string_lossy(),
            "--watch",
            &project.to_string_lossy(),
            "--no-ipc",
            "--no-script",
            "--no-push",
            "--once",
            "--tick-ms",
            "100",
            "--poll-ms",
            "60000",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "ditd --once failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify catch-up recorded the set into `.dit/`.
    let registry = Registry::new(vec![&Ableton]).unwrap();
    let repo = Repo::open(&project, &registry).unwrap();
    let sets = repo.sets().unwrap();
    assert_eq!(sets.len(), 1, "expected catch-up to record 1 set");
    let set_id = sets.keys().next().unwrap();
    let log = repo.log(set_id, "main").unwrap();
    assert_eq!(log.len(), 1, "expected 1 recorded save from catch-up");
}

#[test]
fn ditd_serves_ipc_commands_enforces_single_instance_and_shuts_down_cleanly() {
    if std::env::var_os("DIT_SKIP_FS_TESTS").is_some() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let cfg = base.join("config");
    let home = base.join("home");
    let socket = cfg.join("dit.sock");
    let project = base.join("Live IPC Project");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&home).unwrap();
    copy_set(&project);

    let mut child = Command::new(DITD)
        .args([
            "--config-dir",
            &cfg.to_string_lossy(),
            "--home",
            &home.to_string_lossy(),
            "--socket",
            &socket.to_string_lossy(),
            "--no-script",
            "--no-push",
            "--tick-ms",
            "100",
            "--poll-ms",
            "60000",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut client = wait_for_ipc(&socket);
    client.ping().expect("ping over IPC should succeed");
    // Headless show_panel is a clean no-op.
    client
        .show_panel()
        .expect("show_panel over IPC should succeed as a no-op");

    // Wait until `launched: true` is reported over `daemon status --json`.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut sink = io::sink();
        let done = client
            .run(
                Run {
                    cwd: base.clone(),
                    env: Env::default(),
                    argv: vec!["daemon".into(), "status".into(), "--json".into()],
                },
                &mut sink,
            )
            .unwrap();
        assert_eq!(done.code, 0, "{done:?}");
        let status: serde_json::Value = serde_json::from_str(&done.stdout).unwrap();
        if status["launched"] == serde_json::json!(true) {
            assert_eq!(status["remoteAttached"], serde_json::json!(false));
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for launched");
        thread::sleep(Duration::from_millis(50));
    }

    // Initialise a new project via IPC and verify ditd tracks it.
    let mut sink = io::sink();
    let init_done = client
        .run(
            Run {
                cwd: project.clone(),
                env: Env::default(),
                argv: vec!["init".into()],
            },
            &mut sink,
        )
        .unwrap();
    assert_eq!(init_done.code, 0, "{init_done:?}");
    assert!(project.join(".dit").is_dir());

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let done = client
            .run(
                Run {
                    cwd: base.clone(),
                    env: Env::default(),
                    argv: vec!["daemon".into(), "status".into(), "--json".into()],
                },
                &mut sink,
            )
            .unwrap();
        let status: serde_json::Value = serde_json::from_str(&done.stdout).unwrap();
        let tracked = status["trackedRepos"].as_array().unwrap();
        if !tracked.is_empty() {
            assert_eq!(PathBuf::from(tracked[0].as_str().unwrap()), project);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for tracked repo"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // A second ditd targeting the same IPC socket must fail cleanly.
    let duplicate = Command::new(DITD)
        .args([
            "--config-dir",
            &cfg.to_string_lossy(),
            "--home",
            &home.to_string_lossy(),
            "--socket",
            &socket.to_string_lossy(),
            "--no-script",
            "--no-push",
        ])
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    let dup_err = String::from_utf8_lossy(&duplicate.stderr);
    assert!(dup_err.contains("already listening"), "{dup_err}");

    // Request graceful shutdown via IPC and verify exit code 0.
    let stop_done = client
        .run(
            Run {
                cwd: base.clone(),
                env: Env::default(),
                argv: vec!["daemon".into(), "stop".into()],
            },
            &mut sink,
        )
        .unwrap();
    assert_eq!(stop_done.code, 0, "{stop_done:?}");
    drop(client);

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "timed out waiting for ditd exit");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "ditd did not exit cleanly: {status:?}");
}
