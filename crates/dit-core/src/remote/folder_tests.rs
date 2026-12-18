//! Unit and integration tests for [`FolderRemote`] and [`HttpRemote`] through the
//! [`super::backend::Remote`] trait.

use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::json;

use super::backend::{CommitSelector, Remote as RemoteBackend};
use super::fetch_objects::FetchError;
use super::folder::{FOLDER_REMOTE_FORMAT, FolderRemote};
use super::http::HttpRemote;
use super::push::{PushError, PushOptions, pending, push_to, set_push_samples_on};
use super::restore::{Progress, RestoreError, restore_from, restore_from_into};
use super::sync::{PullOptions, PullOutcome, SiblingReason, clone_from, fetch_from, pull_from};
use super::test_support::{MockServer, remote_to};
use super::{RemoteError, pack};
use crate::repo::test_support::*;
use crate::repo::{CommitKind, PendingHubOp, PushSamples, RemoteTarget, Repo, Segment, Source};
use crate::store::{ObjectId, ObjectKind, ObjectRead};

fn make_local_repo(root: &Path, body: &str) -> (Repo, String) {
    fs::create_dir_all(root).unwrap();
    let repo = Repo::init(root, &TEST_DAW).unwrap();
    save_main(&repo, body);
    let id = set_id(&repo);
    (repo, id)
}

fn doc_with_sample(seed: u32, blob: &str, rel: &str) -> String {
    format!(
        "<doc>\n<sample kind=\"project\" path=\"{rel}\" rel=\"{rel}\"/>\n<track id=\"{seed}\" name=\"a\"/>\n<blob>{blob}"
    )
}

#[test]
fn folder_remote_init_is_idempotent_and_validates_format_and_daw() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("My Song.dit");

    let remote = FolderRemote::init(&remote_dir, "test", Some("My Song")).unwrap();
    assert!(remote_dir.join("dit-remote.toml").is_file());
    assert!(remote_dir.join("sets.toml").is_file());
    assert!(remote_dir.join("lock").is_file());
    assert!(remote_dir.join("objects").is_dir());
    assert!(remote_dir.join("refs/sets").is_dir());
    assert!(remote_dir.join("logs").is_dir());

    let manifest = remote.manifest().unwrap();
    assert_eq!(manifest.format, FOLDER_REMOTE_FORMAT);
    assert_eq!(manifest.daw, "test");
    assert_eq!(manifest.name.as_deref(), Some("My Song"));
    assert!(!manifest.push_samples);

    // Idempotent with matching format and DAW.
    let again = FolderRemote::init(&remote_dir, "test", None).unwrap();
    assert_eq!(again.manifest().unwrap().name.as_deref(), Some("My Song"));

    // Refuses a different DAW id.
    let err = FolderRemote::init(&remote_dir, "ableton", None)
        .err()
        .expect("different DAW refused");
    assert!(matches!(err, RemoteError::Folder { .. }), "{err:?}");

    // Refuses an unknown format integer on open.
    fs::write(
        remote_dir.join("dit-remote.toml"),
        "format = 99\ndaw = \"test\"\n",
    )
    .unwrap();
    let err = FolderRemote::open(&remote_dir)
        .err()
        .expect("unknown format refused");
    assert!(
        matches!(err, RemoteError::Folder { ref reason, .. } if reason.contains("99")),
        "{err:?}"
    );
}

#[test]
fn folder_remote_full_push_clone_fetch_pull_lifecycle_with_no_http() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Track.dit");
    let machine_a_dir = dir.path().join("Machine A Project");
    let machine_b_dir = dir.path().join("Machine B Project");

    let v1 = xml(1, 2, "kick");
    let v2 = xml(1, 2, "kick+bass");
    let (repo_a, id) = make_local_repo(&machine_a_dir, &v1);
    let c1 = repo_a
        .commit(&id, "main", "Initial", "alice", CommitKind::User)
        .unwrap();

    let remote_a = FolderRemote::init(&remote_dir, "test", Some("Track"))
        .unwrap()
        .with_machine("studio-a")
        .with_machine_id("machine_a_0000000001");
    repo_a.bind_folder_remote(remote_a.root()).unwrap();

    assert_eq!(
        repo_a.remote_target().unwrap(),
        Some(RemoteTarget::Folder(remote_a.root().to_path_buf()))
    );
    assert_eq!(repo_a.remote_binding().unwrap(), None);

    // Pending reports 1 save + 1 commit before push.
    let before = pending(&repo_a, None).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!((before[0].saves, before[0].commits), (1, 1));

    let push_report = push_to(&repo_a, &remote_a, &PushOptions::default()).unwrap();
    assert_eq!(push_report.branches.len(), 1);
    assert_eq!(push_report.branches[0].commits, 1);
    assert!(push_report.branches[0].objects_stored > 0);
    assert_eq!(remote_a.read_ref(&id, "main").unwrap(), Some(c1));
    assert_eq!(remote_a.read_log(&id, "main").unwrap().len(), 1);
    assert!(pending(&repo_a, None).unwrap().is_empty());

    // Clone onto Machine B with zero HTTP involvement.
    let remote_b = FolderRemote::open(&remote_dir)
        .unwrap()
        .with_machine("studio-b")
        .with_machine_id("machine_b_0000000002");
    let clone_report = clone_from(&remote_b, &machine_b_dir, &TEST_DAW, &mut |_| {}).unwrap();
    assert_eq!(clone_report.repo_name, "Track");
    assert_eq!(clone_report.sets.len(), 1);
    assert_eq!(clone_report.sets[0].set_id, id);
    assert_eq!(
        fs::read(machine_b_dir.join("Song.tset")).unwrap(),
        fs::read(machine_a_dir.join("Song.tset")).unwrap()
    );

    let repo_b = Repo::open(&machine_b_dir, &registry()).unwrap();
    assert_eq!(
        repo_b.folder_remote().unwrap().as_deref(),
        Some(remote_b.root())
    );
    assert!(remote_b.matches_repo(&repo_b));

    // Edit & commit on Machine B, then push to folder remote.
    save_main(&repo_b, &v2);
    let c2 = repo_b
        .commit(&id, "main", "Add bass", "bob", CommitKind::User)
        .unwrap();
    push_to(&repo_b, &remote_b, &PushOptions::default()).unwrap();
    assert_eq!(remote_b.read_ref(&id, "main").unwrap(), Some(c2));

    // Fetch on Machine A updates remote tracking ref without touching working file.
    let fetch_report = fetch_from(&repo_a, &remote_a, None, &mut |_| {}).unwrap();
    assert_eq!(fetch_report.updated_refs.len(), 1);
    assert_eq!(fetch_report.updated_refs[0].new_commit, c2);
    assert_eq!(repo_a.read_remote_ref(&id, "main").unwrap(), Some(c2));
    assert_eq!(repo_a.read_ref(&id, "main").unwrap(), Some(c1));
    assert_eq!(
        fs::read(machine_a_dir.join("Song.tset")).unwrap(),
        [MARKER, v1.as_bytes()].concat()
    );

    // Pull on Machine A fast-forwards cleanly in place.
    let pull_report = pull_from(
        &repo_a,
        &remote_a,
        &PullOptions::default(),
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert!(matches!(
        pull_report.outcomes.as_slice(),
        [PullOutcome::FastForwarded { to, .. }] if *to == c2
    ));
    assert_eq!(repo_a.read_ref(&id, "main").unwrap(), Some(c2));
    assert_eq!(
        fs::read(machine_a_dir.join("Song.tset")).unwrap(),
        [MARKER, v2.as_bytes()].concat()
    );
}

#[test]
fn folder_remote_rejects_non_fast_forward_and_pull_writes_sibling_on_divergence() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Diverge.dit");
    let a_dir = dir.path().join("A Project");
    let b_dir = dir.path().join("B Project");

    let (repo_a, id) = make_local_repo(&a_dir, &xml(1, 2, "v1"));
    let _c1 = repo_a
        .commit(&id, "main", "Initial", "alice", CommitKind::User)
        .unwrap();
    let remote = FolderRemote::init(&remote_dir, "test", Some("Diverge")).unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    clone_from(&remote, &b_dir, &TEST_DAW, &mut |_| {}).unwrap();
    let repo_b = Repo::open(&b_dir, &registry()).unwrap();

    // Machine A advances main and pushes.
    save_main(&repo_a, &xml(1, 2, "a-edit"));
    let c_a = repo_a
        .commit(&id, "main", "A edit", "alice", CommitKind::User)
        .unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    // Machine B makes a diverging commit on main.
    let b_doc = xml(1, 2, "b-edit");
    save_main(&repo_b, &b_doc);
    let _c_b = repo_b
        .commit(&id, "main", "B edit", "bob", CommitKind::User)
        .unwrap();

    // Pushing B must be refused as non-fast-forward without moving the remote ref.
    let err = push_to(&repo_b, &remote, &PushOptions::default()).unwrap_err();
    assert!(
        matches!(
            err,
            PushError::Remote(RemoteError::Refused {
                status: 409,
                code: Some(ref code),
                ..
            }) if code == "not_fast_forward"
        ),
        "{err:?}"
    );
    assert_eq!(remote.read_ref(&id, "main").unwrap(), Some(c_a));

    // Pulling B preserves B's working file and writes a sibling for the remote version.
    let pull = pull_from(
        &repo_b,
        &remote,
        &PullOptions {
            date_override: Some("2026-12-18".to_string()),
            ..Default::default()
        },
        |_| false,
        &mut |_| {},
    )
    .unwrap();
    assert!(matches!(
        pull.outcomes.as_slice(),
        [PullOutcome::SiblingWritten {
            reason: SiblingReason::Diverged,
            ..
        }]
    ));
    assert_eq!(
        fs::read(b_dir.join("Song.tset")).unwrap(),
        [MARKER, b_doc.as_bytes()].concat()
    );
}

#[test]
fn folder_remote_branches_rename_delete_set_rename_and_restore_by_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Branches.dit");
    let a_dir = dir.path().join("A Project");
    let b_dir = dir.path().join("B Project");

    let v1 = xml(1, 2, "v1");
    let (repo_a, id) = make_local_repo(&a_dir, &v1);
    let c1 = repo_a
        .commit(&id, "main", "Initial", "alice", CommitKind::User)
        .unwrap();
    let remote = FolderRemote::init(&remote_dir, "test", Some("Branches")).unwrap();
    repo_a.bind_folder_remote(remote.root()).unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    // Clone to B before creating feature branch on A.
    clone_from(&remote, &b_dir, &TEST_DAW, &mut |_| {}).unwrap();
    let _repo_b = Repo::open(&b_dir, &registry()).unwrap();

    // Create branch `alt` on A, edit, commit, push.
    let alt_file = repo_a.checkout_new_branch(&c1, "alt").unwrap();
    write_set(&alt_file, &xml(1, 2, "alt-lead"));
    repo_a.record_save(&alt_file).unwrap();
    let c_alt = repo_a
        .commit(&id, "alt", "Lead idea", "alice", CommitKind::User)
        .unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    // Rename `alt` -> `lead-mix` on remote (and verify main & collisions are refused).
    assert!(remote.rename_branch(&id, "main", "other").is_err());
    assert!(remote.rename_branch(&id, "alt", "Main").is_err());
    remote.rename_branch(&id, "alt", "lead-mix").unwrap();
    assert_eq!(remote.read_ref(&id, "alt").unwrap(), None);
    assert_eq!(remote.read_ref(&id, "lead-mix").unwrap(), Some(c_alt));

    // Delete `lead-mix` on remote (refuses main; preserves objects in store).
    assert!(remote.delete_branch(&id, "main").is_err());
    remote.delete_branch(&id, "lead-mix").unwrap();
    assert_eq!(remote.read_ref(&id, "lead-mix").unwrap(), None);
    assert!(remote.store().contains(&c_alt));

    // Rename set on remote without breaking set_id or refs.
    remote
        .rename_set(&id, "Renamed.tset", "Renamed.tset", None)
        .unwrap();
    let info = remote.inspect().unwrap();
    assert_eq!(info.sets[0].relative_path.as_deref(), Some("Renamed.tset"));

    // Restore a new main commit c2 from B by abbreviated hex prefix!
    let v2 = xml(1, 2, "synth-pass");
    save_main(&repo_a, &v2);
    let c2 = repo_a
        .commit(&id, "main", "Synth pass", "alice", CommitKind::User)
        .unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    let prefix = c2.to_string()[..8].to_string();
    let restored = restore_from(
        std::slice::from_ref(&b_dir),
        &registry(),
        &remote,
        &CommitSelector::HashPrefix(prefix),
        Some("from-folder"),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(restored.branch, "from-folder");
    assert_eq!(restored.commit, c2);
    assert!(restored.fetched > 0);
    assert_eq!(
        fs::read(&restored.file).unwrap(),
        [MARKER, v2.as_bytes()].concat()
    );

    // Numeric HubId is refused cleanly on FolderRemote.
    let hub_id_err = restore_from(
        std::slice::from_ref(&b_dir),
        &registry(),
        &remote,
        &CommitSelector::HubId(42),
        None,
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(hub_id_err, RestoreError::Remote(_)));

    // `restore_from_into` clones into a brand-new folder and checks out the commit.
    let fresh_dir = dir.path().join("Fresh Restore Project");
    let restored_into = restore_from_into(
        &fresh_dir,
        &TEST_DAW,
        &remote,
        &CommitSelector::HashPrefix(c1.to_string()),
        Some("v1"),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(restored_into.branch, "v1");
    assert_eq!(
        fs::read(&restored_into.file).unwrap(),
        [MARKER, v1.as_bytes()].concat()
    );
}

#[test]
fn folder_remote_samples_toggle_and_per_machine_time_segments() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Samples.dit");
    let a_dir = dir.path().join("A Project");
    let b_dir = dir.path().join("B Project");

    fs::create_dir_all(a_dir.join("Samples/Imported")).unwrap();
    let sample_bytes = vec![0xABu8; 300 * 1024]; // > 256 KiB so CDC chunks it!
    fs::write(a_dir.join("Samples/Imported/kick.wav"), &sample_bytes).unwrap();
    let body = doc_with_sample(1, "with-sample", "Samples/Imported/kick.wav");
    let (repo_a, id) = make_local_repo(&a_dir, &body);
    let c1 = repo_a
        .commit(&id, "main", "With sample", "alice", CommitKind::User)
        .unwrap();
    let save1 = repo_a
        .read_save(&repo_a.read_commit(&c1).unwrap().save)
        .unwrap();
    let sample_obj = save1.samples[0].object.expect("sample tracked");

    // Record time segment on A.
    repo_a
        .upsert_segment(
            &id,
            "main",
            &Segment {
                start: 1_000,
                end: 5_000,
                source: Source::Script,
            },
        )
        .unwrap();

    let remote_a = FolderRemote::init(&remote_dir, "test", Some("Samples"))
        .unwrap()
        .with_machine("studio-a")
        .with_machine_id("machine_a_1234567890");
    repo_a.bind_folder_remote(remote_a.root()).unwrap();

    // Default push_samples = false: sample leaf is NOT copied.
    push_to(&repo_a, &remote_a, &PushOptions::default()).unwrap();
    assert!(!remote_a.store().contains(&sample_obj));
    assert_eq!(
        remote_a
            .read_segments(&id, "machine_a_1234567890", "main")
            .unwrap()
            .len(),
        1
    );

    // Enable push_samples on the folder remote and push again: sample leaf + chunks copy over.
    let setting = set_push_samples_on(&repo_a, &remote_a, true).unwrap();
    assert_eq!(
        setting,
        PushSamples {
            enabled: true,
            forced: false,
        }
    );
    let second_push = push_to(&repo_a, &remote_a, &PushOptions::default()).unwrap();
    assert_eq!(second_push.branches[0].samples.commits, 1);
    assert!(remote_a.store().contains(&sample_obj));

    // Clone to B materializes the chunked sample byte-for-byte.
    let remote_b = FolderRemote::open(&remote_dir)
        .unwrap()
        .with_machine("studio-b")
        .with_machine_id("machine_b_9876543210");
    let cloned = clone_from(&remote_b, &b_dir, &TEST_DAW, &mut |_| {}).unwrap();
    assert_eq!(cloned.samples_materialized, 1);
    assert_eq!(
        fs::read(b_dir.join("Samples/Imported/kick.wav")).unwrap(),
        sample_bytes
    );

    // Machine B pushes its own time segments without overwriting Machine A's file.
    remote_b
        .push_segments(
            &id,
            "main",
            "studio-b",
            &[Segment {
                start: 10_000,
                end: 20_000,
                source: Source::Title,
            }],
        )
        .unwrap();
    assert_eq!(
        remote_a
            .read_segments(&id, "machine_a_1234567890", "main")
            .unwrap()[0]
            .end,
        5_000
    );
    assert_eq!(
        remote_b
            .read_segments(&id, "machine_b_9876543210", "main")
            .unwrap()[0]
            .end,
        20_000
    );
}

#[test]
fn folder_remote_advisory_lock_blocks_concurrent_writers_but_not_readers() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Locked.dit");
    let remote = FolderRemote::init(&remote_dir, "test", Some("Locked"))
        .unwrap()
        .with_lock_wait(Duration::from_millis(60));

    // Hold `<remote-root>/lock` explicitly.
    let _held = crate::repo::acquire_lock(remote.root(), Duration::from_secs(1)).unwrap();

    // Readers never lock, so `inspect` succeeds immediately.
    assert_eq!(remote.inspect().unwrap().name, "Locked");

    // Writers time out cleanly while the lock is held.
    let err = remote.set_push_samples(true).unwrap_err();
    assert!(matches!(err, RemoteError::Folder { .. }), "{err:?}");

    // Dropping the lock allows the write to succeed.
    drop(_held);
    assert!(remote.set_push_samples(true).unwrap().enabled);
}

#[test]
fn folder_remote_push_pack_verifies_and_stores_objects() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Pack.dit");
    let a_dir = dir.path().join("A Project");
    let (repo_a, _) = make_local_repo(&a_dir, &xml(1, 2, "pack"));
    let remote = FolderRemote::init(&remote_dir, "test", None).unwrap();

    let id = repo_a
        .store()
        .put(ObjectKind::Blob, b"hello folder pack")
        .unwrap();
    let packed: Vec<Vec<u8>> = pack::packs(repo_a.store(), &[(id, ObjectKind::Blob)], 1024 * 1024)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(packed.len(), 1);

    let stored = remote.push_pack(&packed[0]).unwrap();
    assert_eq!((stored.stored, stored.known), (1, 0));
    let replay = remote.push_pack(&packed[0]).unwrap();
    assert_eq!((replay.stored, replay.known), (0, 1));
    assert_eq!(
        remote.store().get(&id).unwrap(),
        (ObjectKind::Blob, b"hello folder pack".to_vec())
    );

    // Corrupt frame rejected.
    let mut bad = packed[0].clone();
    *bad.last_mut().unwrap() ^= 0xff;
    assert!(remote.push_pack(&bad).is_err());

    // Fetch missing returns FetchError::Incomplete.
    let missing_id = ObjectId::of(ObjectKind::Blob, b"not there");
    let err = remote.fetch_objects(&[missing_id]).unwrap_err();
    assert!(
        matches!(err, FetchError::Incomplete(ref ids) if ids == &[missing_id]),
        "{err:?}"
    );
}

#[test]
fn folder_remote_replays_pending_offline_ops_on_next_push() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("OfflineOps.dit");
    let a_dir = dir.path().join("A Project");

    let (repo_a, id) = make_local_repo(&a_dir, &xml(1, 2, "v1"));
    let c1 = repo_a
        .commit(&id, "main", "Initial", "alice", CommitKind::User)
        .unwrap();
    let alt_file = repo_a.checkout_new_branch(&c1, "alt").unwrap();
    write_set(&alt_file, &xml(1, 2, "pad"));
    repo_a.record_save(&alt_file).unwrap();
    repo_a
        .commit(&id, "alt", "Pad", "alice", CommitKind::User)
        .unwrap();

    let remote = FolderRemote::init(&remote_dir, "test", Some("OfflineOps")).unwrap();
    repo_a.bind_folder_remote(remote.root()).unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();
    assert!(remote.read_ref(&id, "alt").unwrap().is_some());

    // Queue an offline branch rename under the folder binding key, then push.
    let binding = remote.binding_key();
    repo_a
        .queue_pending_hub_op(
            &binding,
            PendingHubOp::RenameBranch {
                set_id: id.clone(),
                old_name: "alt".to_string(),
                new_name: "pad-mix".to_string(),
            },
        )
        .unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();
    assert!(remote.read_ref(&id, "alt").unwrap().is_none());
    assert!(remote.read_ref(&id, "pad-mix").unwrap().is_some());
    assert!(repo_a.pending_hub_ops(&binding).unwrap().is_empty());
}

#[test]
fn http_remote_implements_remote_trait_for_inspect_missing_branch_ops_and_lookup() {
    let commit_id = ObjectId::of(ObjectKind::Commit, b"fake commit body");
    let save_id = ObjectId::of(ObjectKind::Save, b"fake save body");
    let missing_id = ObjectId::of(ObjectKind::Blob, b"missing blob");

    let server = MockServer::start(vec![
        // 1. inspect() -> GET /api/dit/v1/repos/7
        (
            200,
            json!({
                "id": 7,
                "projectId": 42,
                "name": "Studio Project",
                "daw": "test",
                "pushSamples": false,
                "pushSamplesForced": false,
                "sets": [{
                    "ditSetId": "set123",
                    "sessionId": 10,
                    "sessionName": "Song",
                    "relativePath": "Song.tset",
                    "branches": [{
                        "name": "main",
                        "headCommitHash": commit_id.to_string(),
                        "saveHash": save_id.to_string()
                    }]
                }]
            })
            .to_string(),
        ),
        // 2. missing_objects() -> POST /api/dit/v1/repos/7/objects/missing
        (
            200,
            json!({
                "missing": [missing_id.to_string()],
                "claimed": []
            })
            .to_string(),
        ),
        // 3. upload_limit() -> GET /api/dit/v1/limits
        (200, json!({ "maxBytes": 67108864 }).to_string()),
        // 4. set_push_samples(true) -> PATCH /api/dit/v1/repos/7
        (
            200,
            json!({
                "id": 7,
                "projectId": 42,
                "name": "Studio Project",
                "sets": [],
                "pushSamples": true,
                "pushSamplesForced": false
            })
            .to_string(),
        ),
        // 5. rename_branch -> PATCH /api/dit/v1/repos/7/sets/set123/branches/alt
        (
            200,
            json!({ "id": 1, "name": "v2", "headCommitHash": null }).to_string(),
        ),
        // 6. delete_branch -> DELETE /api/dit/v1/repos/7/sets/set123/branches/v2
        (204, String::new()),
        // 7. lookup_commit(HubId(99)) -> GET /api/dit/v1/commits/99
        (
            200,
            json!({
                "id": 99,
                "hash": commit_id.to_string(),
                "saveHash": save_id.to_string(),
                "message": "Init",
                "kind": "user",
                "committedAt": "2026-12-18T00:00:00Z",
                "branch": "main",
                "ditSetId": "set123",
                "repoId": 7,
                "repoName": "Studio Project",
                "projectId": 42,
                "sessionId": 10,
                "sessionName": "Song"
            })
            .to_string(),
        ),
    ]);

    let session = remote_to(&server);
    let http = HttpRemote::new(&session, 7);
    let backend: &dyn RemoteBackend = &http;

    let info = backend.inspect().unwrap();
    assert_eq!(info.name, "Studio Project");
    assert_eq!(info.repo_id, 7);
    assert_eq!(info.sets.len(), 1);
    assert_eq!(info.sets[0].branches[0].head_commit, Some(commit_id));
    assert!(!backend.requires_lineage_before_commits());

    let held = backend.missing_objects(&[missing_id]).unwrap();
    assert_eq!(held.missing, vec![missing_id]);
    assert_eq!(backend.upload_limit().unwrap(), Some(67_108_864));

    let samples = backend.set_push_samples(true).unwrap();
    assert!(samples.enabled);

    backend.rename_branch("set123", "alt", "v2").unwrap();
    backend.delete_branch("set123", "v2").unwrap();

    // Commit lookup via trait object populates repo_id when started unbound.
    let lookup_http = HttpRemote::for_commit_lookup(&session);
    let looked = lookup_http
        .lookup_commit(&CommitSelector::HubId(99))
        .unwrap();
    assert_eq!(looked.hash, commit_id);
    assert_eq!(looked.set_id, "set123");
    assert_eq!(lookup_http.repo_id(), 7);

    // HashPrefix is refused cleanly on HttpRemote.
    assert!(
        lookup_http
            .lookup_commit(&CommitSelector::HashPrefix("deadbeef".to_string()))
            .is_err()
    );
}

#[test]
fn http_remote_fetch_objects_maps_409_objects_missing_to_incomplete() {
    let missing_id = ObjectId::of(ObjectKind::Blob, b"gone");
    let server = MockServer::start(vec![(
        409,
        json!({
            "error": "The repo does not hold 1 of the objects asked for",
            "code": "objects_missing",
            "details": { "hashes": [missing_id.to_string()] }
        })
        .to_string(),
    )]);
    let session = remote_to(&server);
    let http = HttpRemote::new(&session, 7);
    let err = http.fetch_objects(&[missing_id]).unwrap_err();
    assert!(
        matches!(err, FetchError::Incomplete(ref ids) if ids == &[missing_id]),
        "{err:?}"
    );
}

#[test]
fn folder_remote_restore_emits_fetching_and_writing_progress() {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().join("Progress.dit");
    let a_dir = dir.path().join("A Project");
    let b_dir = dir.path().join("B Project");

    let (repo_a, id) = make_local_repo(&a_dir, &xml(1, 2, "v1"));
    repo_a
        .commit(&id, "main", "Initial", "alice", CommitKind::User)
        .unwrap();
    let remote = FolderRemote::init(&remote_dir, "test", Some("Progress")).unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    clone_from(&remote, &b_dir, &TEST_DAW, &mut |_| {}).unwrap();

    save_main(&repo_a, &xml(1, 2, "v2"));
    let c2 = repo_a
        .commit(&id, "main", "Second", "alice", CommitKind::User)
        .unwrap();
    push_to(&repo_a, &remote, &PushOptions::default()).unwrap();

    let mut steps = Vec::new();
    let restored = restore_from(
        &[b_dir],
        &registry(),
        &remote,
        &CommitSelector::HashPrefix(c2.to_string()),
        Some("prog"),
        &mut |step| steps.push(step),
    )
    .unwrap();
    assert_eq!(restored.commit, c2);
    assert!(steps.iter().any(|s| matches!(s, Progress::Fetching { .. })));
    assert!(steps.last() == Some(&Progress::Writing));
}
