//! End-to-end CLI tests for bare folder remotes (`dit remote add`, `dit push`, `dit clone`,
//! `dit fetch`, `dit pull`, `dit branch`, `dit restore`, `dit config push-samples`) running
//! completely offline with zero HTTP server, login, or Projammr involvement.

use std::fs;
use std::path::{Path, PathBuf};

use dit_cli::{Context, Env, RemoteSource};
use dit_core::Daw;
use dit_core::remote::{RemoteError, TokenStore};
use dit_daw_ableton::Ableton;
use dit_ipc::Run;
use serde_json::Value;
use tempfile::TempDir;

const PROJECT: &str = "Contract Fixtures Project";
const EMPTY: &str = "Empty Set.als";

/// A [`RemoteSource`] that fails immediately if anything attempts to open an HTTP remote or
/// touch a keyring — proving folder-remote CLI workflows never touch HTTP or auth.
struct OfflineSource {
    _dir: TempDir,
    config: PathBuf,
}

impl OfflineSource {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("dit").join("config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        OfflineSource { _dir: dir, config }
    }

    fn run(&self, cwd: &Path, machine: &str, args: &[&str]) -> (dit_ipc::Done, String) {
        let run = Run {
            cwd: cwd.to_path_buf(),
            env: Env {
                author: Some("tester".to_string()),
                user: Some("tester".to_string()),
                machine: Some(machine.to_string()),
            },
            argv: args.iter().map(|s| s.to_string()).collect(),
        };
        let mut stderr = Vec::new();
        let done = dit_cli::handle(run, &mut stderr, self);
        (done, String::from_utf8_lossy(&stderr).into_owned())
    }

    fn run_ok(&self, cwd: &Path, machine: &str, args: &[&str]) -> String {
        let (done, err) = self.run(cwd, machine, args);
        assert_eq!(
            done.code, 0,
            "dit {args:?} failed (code {}):\nstdout: {}\nstderr: {err}\nrefusal: {:?}",
            done.code, done.stdout, done.refusal
        );
        done.stdout
    }

    fn json(&self, cwd: &Path, machine: &str, args: &[&str]) -> Value {
        let mut full: Vec<&str> = args.to_vec();
        full.push("--json");
        let out = self.run_ok(cwd, machine, &full);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad JSON `{out}`: {e}"))
    }
}

impl RemoteSource for OfflineSource {
    fn config_path(&self) -> Result<PathBuf, RemoteError> {
        Ok(self.config.clone())
    }

    fn tokens(&self) -> Result<Box<dyn TokenStore>, RemoteError> {
        panic!("folder-remote workflow must never access the keyring/token store");
    }

    fn open(&self) -> Result<dit_core::remote::Remote, RemoteError> {
        panic!("folder-remote workflow must never open an HTTP remote");
    }
}

fn copy_fixture_project(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dit-daw-ableton/fixtures")
        .join(PROJECT);
    fs::copy(source.join(EMPTY), dir.join(EMPTY)).unwrap();
    dir
}

fn set_tempo(path: &Path, bpm: &str) {
    let xml = String::from_utf8(Ableton.decode(&fs::read(path).unwrap()).unwrap()).unwrap();
    let tempo = xml.find("<Tempo>").expect("set has tempo");
    let value = tempo + xml[tempo..].find("<Manual Value=\"").unwrap() + "<Manual Value=\"".len();
    let end = value + xml[value..].find('"').unwrap();
    let edited = format!("{}{bpm}{}", &xml[..value], &xml[end..]);
    fs::write(path, Ableton.encode(edited.as_bytes()).unwrap()).unwrap();
}

fn read_tempo(path: &Path) -> String {
    let xml = String::from_utf8(Ableton.decode(&fs::read(path).unwrap()).unwrap()).unwrap();
    let tempo = xml.find("<Tempo>").expect("set has tempo");
    let value = tempo + xml[tempo..].find("<Manual Value=\"").unwrap() + "<Manual Value=\"".len();
    let end = value + xml[value..].find('"').unwrap();
    xml[value..end].to_string()
}

#[test]
fn cli_folder_remote_init_add_push_clone_fetch_pull_branch_and_restore() {
    let workspace = tempfile::tempdir().unwrap();
    let source = OfflineSource::new();

    let machine_a = copy_fixture_project(workspace.path(), "My Song Project");
    let remote_dir = workspace.path().join("Shared").join("My Song.dit");
    let machine_b = workspace.path().join("Machine B Project");

    // 1. Machine A: `dit init`, `dit remote add <path>`, `dit remote -v`.
    source.run_ok(&machine_a, "mac-a", &["init"]);
    let added = source.json(
        &machine_a,
        "mac-a",
        &["remote", "add", remote_dir.to_str().unwrap()],
    );
    assert_eq!(added["initialized"], true);
    assert_eq!(added["daw"], "ableton");
    assert!(remote_dir.join("dit-remote.toml").is_file());

    let shown = source.run_ok(&machine_a, "mac-a", &["remote", "-v"]);
    assert!(shown.contains("folder\t"), "{shown}");
    assert!(shown.contains("(fetch)"), "{shown}");
    assert!(shown.contains("(push)"), "{shown}");

    // 2. Commit on Machine A auto-pushes straight to the folder remote (zero HTTP!).
    let c1_json = source.json(&machine_a, "mac-a", &["commit", "-m", "Initial", EMPTY]);
    assert!(c1_json.get("pushError").is_none(), "{c1_json}");
    let c1_id = c1_json["id"].as_str().unwrap().to_string();

    // 3. Machine B: `dit clone <folder-remote-path> <dest>` works completely offline.
    let cloned = source.json(
        workspace.path(),
        "mac-b",
        &[
            "clone",
            remote_dir.to_str().unwrap(),
            machine_b.to_str().unwrap(),
        ],
    );
    assert_eq!(cloned["sets"].as_array().unwrap().len(), 1);
    assert_eq!(
        Ableton
            .decode(&fs::read(machine_b.join(EMPTY)).unwrap())
            .unwrap(),
        Ableton
            .decode(&fs::read(machine_a.join(EMPTY)).unwrap())
            .unwrap()
    );

    // 4. Machine B edits tempo, commits (auto-pushed), and creates + pushes a branch.
    set_tempo(&machine_b.join(EMPTY), "132");
    let c2_json = source.json(&machine_b, "mac-b", &["commit", "-m", "Bump to 132", EMPTY]);
    let c2_id = c2_json["id"].as_str().unwrap().to_string();

    source.run_ok(&machine_b, "mac-b", &["branch", "remix"]);
    let remix_file = machine_b.join("Empty Set @remix.als");
    set_tempo(&remix_file, "140");
    source.run_ok(
        &machine_b,
        "mac-b",
        &["commit", "-m", "Remix 140", "Empty Set @remix.als"],
    );

    // 5. Machine A: `dit fetch` updates remote refs without modifying working file.
    let fetched = source.json(&machine_a, "mac-a", &["fetch"]);
    assert!(
        fetched["updatedRefs"].as_array().unwrap().len() >= 2,
        "{fetched}"
    );
    assert_eq!(read_tempo(&machine_a.join(EMPTY)), "120");

    // 6. Machine A: `dit pull` fast-forwards main in place and creates the remix branch.
    let pulled = source.json(&machine_a, "mac-a", &["pull"]);
    assert!(
        pulled["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["status"] == "fastForwarded"),
        "{pulled}"
    );
    assert_eq!(read_tempo(&machine_a.join(EMPTY)), "132");
    assert_eq!(read_tempo(&machine_a.join("Empty Set @remix.als")), "140");

    // 7. Rename and delete the remix branch on Machine B — synced directly to the folder remote.
    let renamed = source.json(&machine_b, "mac-b", &["branch", "-m", "remix", "dub"]);
    assert_eq!(renamed["hubSynced"], true);
    let deleted = source.json(&machine_b, "mac-b", &["branch", "-d", "dub"]);
    assert_eq!(deleted["hubSynced"], true);

    // 8. Machine A restores c1 by abbreviated hex prefix via `dit restore`.
    let restored = source.json(
        &machine_a,
        "mac-a",
        &["restore", &c1_id[..8], "--name", "back-to-120"],
    );
    assert_eq!(restored["branch"], "back-to-120");
    assert_eq!(restored["commit"], c1_id);
    assert_eq!(
        read_tempo(&machine_a.join("Empty Set @back-to-120.als")),
        "120"
    );

    // 9. Machine A can also toggle `dit config push-samples on` against the folder remote.
    let samples = source.json(&machine_a, "mac-a", &["config", "push-samples", "on"]);
    assert_eq!(samples["samples"], "pushed");

    // Silence unused warning on Context import if only used via handle.
    let _ = (c2_id, std::any::type_name::<Context<'_>>());
}
