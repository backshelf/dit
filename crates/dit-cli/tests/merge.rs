//! End-to-end CLI tests for `dit merge` and `dit rebase` using real Ableton Live `.als` XML sets.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clap::Parser;
use dit_cli::{Cli, Context, Env, IsOpenFn, RemoteSource};
use dit_core::remote::{Remote, RemoteError, TokenStore};
use dit_core::{Daw, ObjectId, Repo, TrackKind};
use dit_daw_ableton::Ableton;
use dit_daws::registry;
use dit_ipc::Run;
use serde_json::Value;
use tempfile::TempDir;

const SET_NAME: &str = "Merge Song.als";
const FEAT_SET_NAME: &str = "Merge Song @feat.als";

// ---------------------------------------------------------------------------
// Real Ableton Live XML `.als` fixture builder
// ---------------------------------------------------------------------------

struct PointeeAlloc {
    next: i64,
}

impl PointeeAlloc {
    fn new(start: i64) -> Self {
        Self { next: start }
    }

    fn alloc(&mut self) -> i64 {
        let id = self.next;
        self.next += 1;
        id
    }
}

fn render_float_param(
    tag: &str,
    manual: f64,
    min: f64,
    max: f64,
    auto_id: i64,
    mod_id: i64,
) -> String {
    format!(
        concat!(
            "<{tag}>",
            "<LomId Value=\"0\" />",
            "<Manual Value=\"{manual}\" />",
            "<MidiControllerRange><Min Value=\"{min}\" /><Max Value=\"{max}\" /></MidiControllerRange>",
            "<AutomationTarget Id=\"{auto_id}\"><LockEnvelope Value=\"0\" /></AutomationTarget>",
            "<ModulationTarget Id=\"{mod_id}\"><LockEnvelope Value=\"0\" /></ModulationTarget>",
            "</{tag}>\n",
        ),
        tag = tag,
        manual = manual,
        min = min,
        max = max,
        auto_id = auto_id,
        mod_id = mod_id,
    )
}

fn render_bool_param(tag: &str, manual: bool, auto_id: i64) -> String {
    format!(
        concat!(
            "<{tag}>",
            "<LomId Value=\"0\" />",
            "<Manual Value=\"{manual}\" />",
            "<AutomationTarget Id=\"{auto_id}\"><LockEnvelope Value=\"0\" /></AutomationTarget>",
            "<MidiCCOnOffThresholds><Min Value=\"64\" /><Max Value=\"127\" /></MidiCCOnOffThresholds>",
            "</{tag}>\n",
        ),
        tag = tag,
        manual = manual,
        auto_id = auto_id,
    )
}

fn render_eq8(id: i64, freq: f64, alloc: &mut PointeeAlloc) -> String {
    let on_id = alloc.alloc();
    let p_id = alloc.alloc();
    let f_auto = alloc.alloc();
    let f_mod = alloc.alloc();
    format!(
        concat!(
            "<Eq8 Id=\"{id}\">\n",
            "{on}",
            "<Pointee Id=\"{p_id}\" />\n",
            "<Bands.0><ParameterA>{freq}</ParameterA></Bands.0>\n",
            "</Eq8>\n",
        ),
        id = id,
        on = render_bool_param("On", true, on_id),
        p_id = p_id,
        freq = render_float_param("Freq", freq, 10.0, 22000.0, f_auto, f_mod),
    )
}

fn render_reverb(id: i64, dry_wet: f64, alloc: &mut PointeeAlloc) -> String {
    let on_id = alloc.alloc();
    let p_id = alloc.alloc();
    let dw_auto = alloc.alloc();
    let dw_mod = alloc.alloc();
    format!(
        concat!(
            "<Reverb Id=\"{id}\">\n",
            "{on}",
            "<Pointee Id=\"{p_id}\" />\n",
            "{dw}",
            "</Reverb>\n",
        ),
        id = id,
        on = render_bool_param("On", true, on_id),
        p_id = p_id,
        dw = render_float_param("DryWet", dry_wet, 0.0, 1.0, dw_auto, dw_mod),
    )
}

fn render_compressor(id: i64, threshold: f64, alloc: &mut PointeeAlloc) -> String {
    let on_id = alloc.alloc();
    let p_id = alloc.alloc();
    let th_auto = alloc.alloc();
    let th_mod = alloc.alloc();
    format!(
        concat!(
            "<Compressor2 Id=\"{id}\">\n",
            "{on}",
            "<Pointee Id=\"{p_id}\" />\n",
            "{th}",
            "</Compressor2>\n",
        ),
        id = id,
        on = render_bool_param("On", true, on_id),
        p_id = p_id,
        th = render_float_param("Threshold", threshold, 0.0, 1.0, th_auto, th_mod),
    )
}

fn render_envelope(env_id: i64, pointee_id: i64, val: f64) -> String {
    format!(
        concat!(
            "<AutomationEnvelope Id=\"{env_id}\">\n",
            "<EnvelopeTarget><PointeeId Value=\"{pointee_id}\" /></EnvelopeTarget>\n",
            "<Automation><Events>\n",
            "<FloatEvent Id=\"0\" Time=\"-63072000\" Value=\"{val}\" />\n",
            "<FloatEvent Id=\"1\" Time=\"0\" Value=\"{val}\" />\n",
            "</Events></Automation>\n",
            "</AutomationEnvelope>\n",
        ),
        env_id = env_id,
        pointee_id = pointee_id,
        val = val,
    )
}

#[derive(Clone)]
struct TrackSpec {
    kind: TrackKind,
    id: i64,
    name: String,
    volume: f64,
    pan: f64,
    devices: Vec<DeviceSpec>,
}

#[derive(Clone)]
enum DeviceSpec {
    Eq8(f64),
    Reverb(f64),
    Compressor(f64),
}

impl TrackSpec {
    fn new(kind: TrackKind, id: i64, name: &str) -> Self {
        Self {
            kind,
            id,
            name: name.to_string(),
            volume: 0.85,
            pan: 0.0,
            devices: Vec::new(),
        }
    }
}

fn render_track(spec: &TrackSpec, alloc: &mut PointeeAlloc) -> String {
    let tag = match spec.kind {
        TrackKind::Audio => "AudioTrack",
        TrackKind::Midi => "MidiTrack",
        _ => unreachable!("test tracks are audio or midi"),
    };
    let mixer_on = alloc.alloc();
    let mixer_p = alloc.alloc();
    let speaker = alloc.alloc();
    let pan_a = alloc.alloc();
    let pan_m = alloc.alloc();
    let vol_a = alloc.alloc();
    let vol_m = alloc.alloc();
    let seq_on = alloc.alloc();
    let seq_p = alloc.alloc();

    let mut devices_xml = String::new();
    for (idx, dev) in spec.devices.iter().enumerate() {
        let dev_id = idx as i64;
        match *dev {
            DeviceSpec::Eq8(freq) => devices_xml.push_str(&render_eq8(dev_id, freq, alloc)),
            DeviceSpec::Reverb(dw) => devices_xml.push_str(&render_reverb(dev_id, dw, alloc)),
            DeviceSpec::Compressor(th) => {
                devices_xml.push_str(&render_compressor(dev_id, th, alloc))
            }
        }
    }
    let devices_block = if devices_xml.is_empty() {
        "<DeviceChain><Devices /></DeviceChain>\n".to_string()
    } else {
        format!("<DeviceChain><Devices>\n{devices_xml}</Devices></DeviceChain>\n")
    };

    let mut clip_slots = String::new();
    for s in 0..2 {
        let _ = writeln!(
            clip_slots,
            "<ClipSlot Id=\"{s}\"><LomId Value=\"0\" /><ClipSlot><Value /></ClipSlot><HasStop Value=\"true\" /></ClipSlot>"
        );
    }

    format!(
        concat!(
            "<{tag} Id=\"{id}\">\n",
            "<IsContentSelectedInDocument Value=\"false\" />\n",
            "<Name><EffectiveName Value=\"{name}\" /><UserName Value=\"{name}\" /></Name>\n",
            "<Color Value=\"12\" />\n",
            "<AutomationEnvelopes><Envelopes /></AutomationEnvelopes>\n",
            "<TrackGroupId Value=\"-1\" />\n",
            "<DeviceChain>\n",
            "<AutomationLanes><AutomationLanes><AutomationLane Id=\"0\"><SelectedEnvelope Value=\"0\" /><LaneHeight Value=\"68\" /></AutomationLane></AutomationLanes></AutomationLanes>\n",
            "<AudioInputRouting><Target Value=\"AudioIn/External/S0\" /><UpperDisplayString Value=\"Ext. In\" /><LowerDisplayString Value=\"1/2\" /></AudioInputRouting>\n",
            "<AudioOutputRouting><Target Value=\"AudioOut/Master\" /><UpperDisplayString Value=\"Master\" /><LowerDisplayString Value=\"\" /></AudioOutputRouting>\n",
            "<MidiOutputRouting><Target Value=\"MidiOut/None\" /><UpperDisplayString Value=\"None\" /><LowerDisplayString Value=\"\" /></MidiOutputRouting>\n",
            "<Mixer>\n",
            "{mixer_on}",
            "<Pointee Id=\"{mixer_p}\" />\n",
            "<Sends />\n",
            "{speaker}",
            "{pan}",
            "{volume}",
            "</Mixer>\n",
            "<MainSequencer>\n",
            "{seq_on}",
            "<Pointee Id=\"{seq_p}\" />\n",
            "<ClipSlotList>\n{clip_slots}</ClipSlotList>\n",
            "<ClipTimeable><ArrangerAutomation><Events /></ArrangerAutomation></ClipTimeable>\n",
            "</MainSequencer>\n",
            "{devices_block}",
            "</DeviceChain>\n",
            "</{tag}>\n",
        ),
        tag = tag,
        id = spec.id,
        name = spec.name,
        mixer_on = render_bool_param("On", true, mixer_on),
        mixer_p = mixer_p,
        speaker = render_bool_param("Speaker", true, speaker),
        pan = render_float_param("Pan", spec.pan, -1.0, 1.0, pan_a, pan_m),
        volume = render_float_param(
            "Volume",
            spec.volume,
            0.0003162277571,
            1.99526238,
            vol_a,
            vol_m
        ),
        seq_on = render_bool_param("On", true, seq_on),
        seq_p = seq_p,
        clip_slots = clip_slots,
        devices_block = devices_block,
    )
}

fn build_als_bytes(tracks: &[TrackSpec], tempo: f64) -> Vec<u8> {
    let mut tracks_xml = String::new();
    let mut max_next = 100_000i64;
    for track in tracks {
        // Give each track its own non-overlapping pointee ID range so editing one track never
        // shifts pointee IDs in untouched tracks (matching how Live appends from NextPointeeId).
        let mut track_alloc = PointeeAlloc::new(track.id * 1_000);
        tracks_xml.push_str(&render_track(track, &mut track_alloc));
        max_next = max_next.max(track_alloc.next);
    }
    let mut main_alloc = PointeeAlloc::new(100_000);
    let main_on = main_alloc.alloc();
    let main_p = main_alloc.alloc();
    let tempo_a = main_alloc.alloc();
    let tempo_m = main_alloc.alloc();
    let main_vol_a = main_alloc.alloc();
    let main_vol_m = main_alloc.alloc();
    let next_pointee = max_next.max(main_alloc.next);

    let xml = format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Ableton MajorVersion=\"5\" MinorVersion=\"13.0_13013\" SchemaChangeCount=\"2\" Creator=\"Ableton Live 13.0b26\">\n",
            "<LiveSet>\n",
            "<NextPointeeId Value=\"{next_pointee}\" />\n",
            "<Tracks>\n{tracks_xml}</Tracks>\n",
            "<MainTrack>\n",
            "<Name><EffectiveName Value=\"Main\" /><UserName Value=\"\" /></Name>\n",
            "<AutomationEnvelopes><Envelopes>\n",
            "{tempo_env}",
            "</Envelopes></AutomationEnvelopes>\n",
            "<DeviceChain><Mixer>\n",
            "{main_on}",
            "<Pointee Id=\"{main_p}\" />\n",
            "{tempo_param}",
            "{main_vol}",
            "</Mixer><DeviceChain><Devices /></DeviceChain></DeviceChain>\n",
            "</MainTrack>\n",
            "<SendsPre />\n",
            "<Scenes>\n",
            "<Scene Id=\"0\"><Name Value=\"Scene 0\" /><Tempo Value=\"120\" /></Scene>\n",
            "<Scene Id=\"1\"><Name Value=\"Scene 1\" /><Tempo Value=\"120\" /></Scene>\n",
            "</Scenes>\n",
            "</LiveSet>\n",
            "</Ableton>\n",
        ),
        next_pointee = next_pointee,
        tracks_xml = tracks_xml,
        tempo_env = render_envelope(0, tempo_a, tempo),
        main_on = render_bool_param("On", true, main_on),
        main_p = main_p,
        tempo_param = render_float_param("Tempo", tempo, 20.0, 999.0, tempo_a, tempo_m),
        main_vol = render_float_param(
            "Volume",
            1.0,
            0.0003162277571,
            1.99526238,
            main_vol_a,
            main_vol_m
        ),
    );
    Ableton.encode(xml.as_bytes()).expect("encode .als")
}

fn write_als(path: &Path, tracks: &[TrackSpec], tempo: f64) {
    fs::write(path, build_als_bytes(tracks, tempo)).expect("write .als");
}

fn parse_als(path: &Path) -> dit_core::SetMeta {
    let bytes = fs::read(path).expect("read .als");
    let xml = Ableton.decode(&bytes).expect("decode .als");
    Ableton.parse(&xml).expect("parse .als")
}

fn base_tracks() -> Vec<TrackSpec> {
    vec![
        TrackSpec::new(TrackKind::Audio, 1, "Drums"),
        TrackSpec::new(TrackKind::Midi, 2, "Bass"),
        TrackSpec::new(TrackKind::Midi, 3, "Synth"),
    ]
}

// ---------------------------------------------------------------------------
// Test harness (in-process via `dit_cli::handle` / `dit_cli::run`, plus binary)
// ---------------------------------------------------------------------------

struct OfflineSource {
    config: PathBuf,
}

impl RemoteSource for OfflineSource {
    fn config_path(&self) -> Result<PathBuf, RemoteError> {
        Ok(self.config.clone())
    }

    fn tokens(&self) -> Result<Box<dyn TokenStore>, RemoteError> {
        Err(RemoteError::NoKeyring)
    }

    fn open(&self) -> Result<Remote, RemoteError> {
        Err(RemoteError::NoInstance)
    }
}

struct Harness {
    _root: TempDir,
    home: PathBuf,
    project: PathBuf,
    source: OfflineSource,
}

impl Harness {
    fn new(tracks: &[TrackSpec]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("Merge Test Project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        write_als(&project.join(SET_NAME), tracks, 120.0);
        let config = home.join("dit").join("config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        Harness {
            _root: root,
            home,
            project,
            source: OfflineSource { config },
        }
    }

    fn main_file(&self) -> PathBuf {
        self.project.join(SET_NAME)
    }

    fn feat_file(&self) -> PathBuf {
        self.project.join(FEAT_SET_NAME)
    }

    fn run(&self, args: &[&str]) -> (dit_ipc::Done, String) {
        let run = Run {
            cwd: self.project.clone(),
            env: Env {
                author: Some("tester".to_string()),
                user: Some("tester".to_string()),
                machine: Some("studio".to_string()),
            },
            argv: args.iter().map(|s| s.to_string()).collect(),
        };
        let mut stderr = Vec::new();
        let done = dit_cli::handle(run, &mut stderr, &self.source);
        (done, String::from_utf8(stderr).unwrap())
    }

    fn run_ok_json(&self, args: &[&str]) -> Value {
        let mut full = args.to_vec();
        full.push("--json");
        let (done, stderr) = self.run(&full);
        assert_eq!(
            done.code, 0,
            "dit {full:?} failed: {:?} (stderr: {stderr})",
            done.refusal
        );
        serde_json::from_str(&done.stdout).expect("valid json stdout")
    }

    fn run_json_any(&self, args: &[&str]) -> (dit_ipc::Done, Value) {
        let mut full = args.to_vec();
        full.push("--json");
        let (done, _) = self.run(&full);
        let parsed: Value = serde_json::from_str(&done.stdout)
            .unwrap_or_else(|e| panic!("expected JSON stdout for {full:?}, got {:?}: {e}", done));
        (done, parsed)
    }

    fn run_with_is_open<'a>(
        &self,
        args: &[&str],
        is_open: &'a IsOpenFn<'a>,
    ) -> Result<dit_cli::Done, String> {
        let argv = std::iter::once("dit").chain(args.iter().copied());
        let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
        let mut stderr = Vec::new();
        let mut cx = Context::new(
            Env {
                author: Some("tester".to_string()),
                user: Some("tester".to_string()),
                machine: Some("studio".to_string()),
            },
            &mut stderr,
            &self.source,
        );
        cx.is_open = Some(is_open);
        dit_cli::run(cli, &self.project, &mut cx).map_err(|e| e.to_string())
    }

    fn run_bin(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dit"))
            .args(args)
            .current_dir(&self.project)
            .env("DIT_HOME", &self.home)
            .env("DIT_CONFIG_DIR", self.home.join("dit"))
            .env("DIT_AUTHOR", "tester")
            .env("DIT_MACHINE", "studio")
            .output()
            .expect("spawn dit binary")
    }

    fn init_and_branch_feat(&self) -> (String, ObjectId) {
        let (init_done, _) = self.run(&["init"]);
        assert_eq!(init_done.code, 0, "{:?}", init_done.refusal);
        let (commit_done, _) = self.run(&["commit", "--no-push", "-m", "base", SET_NAME]);
        assert_eq!(commit_done.code, 0, "{:?}", commit_done.refusal);
        let (branch_done, _) = self.run(&["branch", "feat", "--set", SET_NAME]);
        assert_eq!(branch_done.code, 0, "{:?}", branch_done.refusal);

        let repo = Repo::open(&self.project, &registry()).unwrap();
        let set_id = repo.sets().unwrap().into_keys().next().unwrap();
        let base_head = repo.read_ref(&set_id, "main").unwrap().unwrap();
        (set_id, base_head)
    }
}

fn live_prefs_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Preferences/Ableton/Live 12.4.0")
    } else if cfg!(target_os = "windows") {
        home.join("AppData/Roaming/Ableton/Live 12.4.0/Preferences")
    } else {
        home.join(".config/Ableton/Live 12.4.0")
    }
}

// ---------------------------------------------------------------------------
// 1. Clean 3-way merge -> 2-parent merge commit + valid Ableton XML + up-to-date
// ---------------------------------------------------------------------------

#[test]
fn clean_three_way_merge_creates_two_parent_commit_and_valid_ableton_set() {
    let h = Harness::new(&base_tracks());
    let (set_id, _base_head) = h.init_and_branch_feat();

    // `main` modifies Drums (Track 1) with an EQ Eight.
    let mut main_tracks = base_tracks();
    main_tracks[0].devices.push(DeviceSpec::Eq8(440.0));
    main_tracks[0].volume = 0.72;
    write_als(&h.main_file(), &main_tracks, 120.0);
    let (c_main, _) = h.run(&["commit", "--no-push", "-m", "eq drums", SET_NAME]);
    assert_eq!(c_main.code, 0, "{:?}", c_main.refusal);

    // `feat` modifies Bass (Track 2) with Reverb and adds Lead (Track 4).
    let mut feat_tracks = base_tracks();
    feat_tracks[1].devices.push(DeviceSpec::Reverb(0.35));
    let mut lead = TrackSpec::new(TrackKind::Midi, 4, "Lead");
    lead.devices.push(DeviceSpec::Compressor(0.5));
    feat_tracks.push(lead);
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    let (c_feat, _) = h.run(&[
        "commit",
        "--no-push",
        "-m",
        "reverb bass + lead",
        FEAT_SET_NAME,
    ]);
    assert_eq!(c_feat.code, 0, "{:?}", c_feat.refusal);

    let repo_before = Repo::open(&h.project, &registry()).unwrap();
    let main_head_before = repo_before.read_ref(&set_id, "main").unwrap().unwrap();
    let feat_head = repo_before.read_ref(&set_id, "feat").unwrap().unwrap();

    // Clean 3-way merge of `feat` into `main`.
    let merged = h.run_ok_json(&["merge", "feat"]);
    assert_eq!(merged["status"], "merged");
    assert_eq!(merged["setId"], set_id);
    assert_eq!(merged["targetBranch"], "main");
    assert_eq!(merged["sourceBranch"], "feat");
    let merge_commit_hex = merged["commit"].as_str().unwrap();

    let added = merged["report"]["tracksAddedFromTheirs"]
        .as_array()
        .unwrap();
    assert!(added.iter().any(|v| v == "Lead"), "{merged:?}");
    let taken = merged["report"]["tracksTakenFromTheirs"]
        .as_array()
        .unwrap();
    assert!(taken.iter().any(|v| v == "Bass"), "{merged:?}");
    let kept = merged["report"]["tracksKeptFromOurs"].as_array().unwrap();
    assert!(kept.iter().any(|v| v == "Drums"), "{merged:?}");

    // Verify 2-parent merge commit in `.dit/`.
    let repo_after = Repo::open(&h.project, &registry()).unwrap();
    let new_main_head = repo_after.read_ref(&set_id, "main").unwrap().unwrap();
    assert_eq!(new_main_head.to_string(), merge_commit_hex);
    let commit = repo_after.read_commit(&new_main_head).unwrap();
    assert_eq!(commit.parent, Some(main_head_before));
    assert_eq!(commit.merge_parent, Some(feat_head));
    assert!(repo_after.merge_state().unwrap().is_none());

    // Verify merged `.als` decodes and parses cleanly with Ableton and contains all tracks/devices.
    let meta = parse_als(&h.main_file());
    let structure = meta.structure.expect("parsed set structure");
    let track_names: Vec<&str> = structure.tracks.iter().map(|t| t.name.as_str()).collect();
    assert!(track_names.contains(&"Drums"), "{track_names:?}");
    assert!(track_names.contains(&"Bass"), "{track_names:?}");
    assert!(track_names.contains(&"Synth"), "{track_names:?}");
    assert!(track_names.contains(&"Lead"), "{track_names:?}");

    let drums = structure.tracks.iter().find(|t| t.name == "Drums").unwrap();
    assert!(
        drums.devices.iter().any(|d| d.contains("EQ Eight")),
        "drums devices: {:?}",
        drums.devices
    );
    let bass = structure.tracks.iter().find(|t| t.name == "Bass").unwrap();
    assert!(
        bass.devices.iter().any(|d| d.contains("Reverb")),
        "bass devices: {:?}",
        bass.devices
    );

    // Second merge is up-to-date.
    let up_to_date = h.run_ok_json(&["merge", "feat"]);
    assert_eq!(up_to_date["status"], "up-to-date");
    assert_eq!(up_to_date["head"], merge_commit_hex);
}

// ---------------------------------------------------------------------------
// 2. Fast-forward merge
// ---------------------------------------------------------------------------

#[test]
fn merge_fast_forwards_when_target_is_ancestor_of_source() {
    let h = Harness::new(&base_tracks());
    let (set_id, _) = h.init_and_branch_feat();

    let mut feat_tracks = base_tracks();
    feat_tracks[1].devices.push(DeviceSpec::Reverb(0.4));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    let (c_feat, _) = h.run(&["commit", "--no-push", "-m", "reverb bass", FEAT_SET_NAME]);
    assert_eq!(c_feat.code, 0, "{:?}", c_feat.refusal);

    let repo = Repo::open(&h.project, &registry()).unwrap();
    let feat_head = repo.read_ref(&set_id, "feat").unwrap().unwrap();

    let ff = h.run_ok_json(&["merge", "feat"]);
    assert_eq!(ff["status"], "fast-forward");
    assert_eq!(ff["head"], feat_head.to_string());
    assert_eq!(repo.read_ref(&set_id, "main").unwrap(), Some(feat_head));

    let meta = parse_als(&h.main_file());
    let bass = meta
        .structure
        .unwrap()
        .tracks
        .into_iter()
        .find(|t| t.name == "Bass")
        .unwrap();
    assert!(bass.devices.iter().any(|d| d.contains("Reverb")));
}

// ---------------------------------------------------------------------------
// 3. Conflicted merge -> JSON conflict listing -> --continue --pick ours & theirs
// ---------------------------------------------------------------------------

fn setup_conflicted_merge() -> (Harness, String) {
    let h = Harness::new(&base_tracks());
    let (set_id, _) = h.init_and_branch_feat();

    // `main` adds EQ Eight to Bass (Track 2).
    let mut main_tracks = base_tracks();
    main_tracks[1].devices.push(DeviceSpec::Eq8(320.0));
    main_tracks[1].volume = 0.70;
    write_als(&h.main_file(), &main_tracks, 120.0);
    let (c_main, _) = h.run(&["commit", "--no-push", "-m", "eq bass", SET_NAME]);
    assert_eq!(c_main.code, 0, "{:?}", c_main.refusal);

    // `feat` adds Reverb to Bass (Track 2) -> conflicts on `track:MidiTrack:2`.
    let mut feat_tracks = base_tracks();
    feat_tracks[1].devices.push(DeviceSpec::Reverb(0.6));
    feat_tracks[1].pan = 0.25;
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    let (c_feat, _) = h.run(&["commit", "--no-push", "-m", "reverb bass", FEAT_SET_NAME]);
    assert_eq!(c_feat.code, 0, "{:?}", c_feat.refusal);

    (h, set_id)
}

#[test]
fn conflicted_merge_lists_full_json_conflicts_and_resolves_with_ours() {
    let (h, set_id) = setup_conflicted_merge();

    let (done, conflicts_json) = h.run_json_any(&["merge", "feat"]);
    assert_eq!(done.code, 1, "conflicts must exit non-zero");
    assert!(done.refusal.is_some());
    assert_eq!(conflicts_json["status"], "conflicts");
    assert_eq!(conflicts_json["setId"], set_id);
    assert_eq!(conflicts_json["targetBranch"], "main");
    assert_eq!(conflicts_json["sourceBranch"], "feat");

    let conflicts = conflicts_json["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1);
    let c = &conflicts[0];
    assert_eq!(c["key"], "track:MidiTrack:2");
    assert_eq!(c["trackId"], 2);
    assert_eq!(c["name"], "Bass");
    assert_eq!(c["kind"], "midi");
    assert!(c["ours"].is_object());
    assert!(c["theirs"].is_object());
    assert!(c["oursDiff"].is_object());
    assert!(c["theirsDiff"].is_object());

    // Continue without picking refuses cleanly.
    let (missing_pick, _) = h.run(&["merge", "--continue"]);
    assert_eq!(missing_pick.code, 1);
    assert!(
        missing_pick
            .refusal
            .as_deref()
            .unwrap()
            .contains("track:MidiTrack:2"),
        "{:?}",
        missing_pick.refusal
    );

    // Continue with `--pick track:MidiTrack:2=ours` completes the merge keeping EQ Eight.
    let resolved = h.run_ok_json(&["merge", "--continue", "--pick", "track:MidiTrack:2=ours"]);
    assert_eq!(resolved["status"], "merged");

    let meta = parse_als(&h.main_file());
    let bass = meta
        .structure
        .unwrap()
        .tracks
        .into_iter()
        .find(|t| t.name == "Bass")
        .unwrap();
    assert!(
        bass.devices.iter().any(|d| d.contains("EQ Eight")),
        "expected ours EQ Eight, got {:?}",
        bass.devices
    );
    assert!(!bass.devices.iter().any(|d| d.contains("Reverb")));
}

#[test]
fn conflicted_merge_resolves_with_theirs_and_prints_actionable_text() {
    let (h, _) = setup_conflicted_merge();

    // Human text mode shows conflict key and exact `--pick` + `--continue` / `--abort` instructions.
    let (done, _) = h.run(&["merge", "feat"]);
    assert_eq!(done.code, 1);
    assert!(done.stdout.contains("track:MidiTrack:2"), "{}", done.stdout);
    assert!(
        done.stdout
            .contains("dit merge --continue --pick track:MidiTrack:2=ours|theirs"),
        "{}",
        done.stdout
    );
    assert!(done.stdout.contains("dit merge --abort"), "{}", done.stdout);

    // Continue with `--pick track:MidiTrack:2=theirs` takes Reverb from `feat`.
    let resolved = h.run_ok_json(&["merge", "--continue", "--pick", "track:MidiTrack:2=theirs"]);
    assert_eq!(resolved["status"], "merged");

    let meta = parse_als(&h.main_file());
    let bass = meta
        .structure
        .unwrap()
        .tracks
        .into_iter()
        .find(|t| t.name == "Bass")
        .unwrap();
    assert!(
        bass.devices.iter().any(|d| d.contains("Reverb")),
        "expected theirs Reverb, got {:?}",
        bass.devices
    );
    assert!(!bass.devices.iter().any(|d| d.contains("EQ Eight")));
}

#[test]
fn merge_with_upfront_pick_completes_in_one_command() {
    let (h, _) = setup_conflicted_merge();

    let resolved = h.run_ok_json(&["merge", "feat", "--pick", "track:MidiTrack:2=theirs"]);
    assert_eq!(resolved["status"], "merged");

    let meta = parse_als(&h.main_file());
    let bass = meta
        .structure
        .unwrap()
        .tracks
        .into_iter()
        .find(|t| t.name == "Bass")
        .unwrap();
    assert!(bass.devices.iter().any(|d| d.contains("Reverb")));
}

// ---------------------------------------------------------------------------
// 4. Conflicted merge -> --abort leaves working file & ref untouched
// ---------------------------------------------------------------------------

#[test]
fn conflicted_merge_abort_leaves_working_file_and_ref_untouched() {
    let (h, set_id) = setup_conflicted_merge();
    let main_bytes_before = fs::read(h.main_file()).unwrap();
    let repo = Repo::open(&h.project, &registry()).unwrap();
    let main_head_before = repo.read_ref(&set_id, "main").unwrap().unwrap();

    let (done, conflicts_json) = h.run_json_any(&["merge", "feat"]);
    assert_eq!(done.code, 1);
    assert_eq!(conflicts_json["status"], "conflicts");
    assert!(repo.merge_state().unwrap().is_some());

    let aborted = h.run_ok_json(&["merge", "--abort"]);
    assert_eq!(aborted["status"], "aborted");
    assert_eq!(aborted["targetBranch"], "main");
    assert_eq!(aborted["sourceBranch"], "feat");

    assert!(repo.merge_state().unwrap().is_none());
    assert_eq!(
        repo.read_ref(&set_id, "main").unwrap(),
        Some(main_head_before)
    );
    assert_eq!(fs::read(h.main_file()).unwrap(), main_bytes_before);
}

// ---------------------------------------------------------------------------
// 5. Multi-commit rebase: clean + mid-rebase conflict -> continue & abort
// ---------------------------------------------------------------------------

#[test]
fn clean_multi_commit_rebase_replays_commits_onto_main() {
    let h = Harness::new(&base_tracks());
    let (set_id, _) = h.init_and_branch_feat();

    // `main` edits Drums (Track 1).
    let mut main_tracks = base_tracks();
    main_tracks[0].devices.push(DeviceSpec::Eq8(200.0));
    write_als(&h.main_file(), &main_tracks, 120.0);
    let (c_main, _) = h.run(&["commit", "--no-push", "-m", "eq drums", SET_NAME]);
    assert_eq!(c_main.code, 0, "{:?}", c_main.refusal);

    // `feat` makes 2 non-conflicting commits on Bass (Track 2) and Synth (Track 3).
    let mut feat_tracks = base_tracks();
    feat_tracks[1].devices.push(DeviceSpec::Reverb(0.4));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    let (c1, _) = h.run(&["commit", "--no-push", "-m", "reverb bass", FEAT_SET_NAME]);
    assert_eq!(c1.code, 0, "{:?}", c1.refusal);

    feat_tracks[2].devices.push(DeviceSpec::Compressor(0.3));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    let (c2, _) = h.run(&["commit", "--no-push", "-m", "comp synth", FEAT_SET_NAME]);
    assert_eq!(c2.code, 0, "{:?}", c2.refusal);

    let repo = Repo::open(&h.project, &registry()).unwrap();
    let main_head = repo.read_ref(&set_id, "main").unwrap().unwrap();

    // Rebase `feat` onto `main` (without needing `--set` when `feat` is the only other branch).
    let rebased = h.run_ok_json(&["rebase", "main"]);
    assert_eq!(rebased["status"], "rebased");
    assert_eq!(rebased["targetBranch"], "feat");
    assert_eq!(rebased["ontoBranch"], "main");
    assert_eq!(rebased["total"], 2);
    assert_eq!(rebased["replayed"].as_array().unwrap().len(), 2);

    // Verify linear commit graph: feat_head -> replayed_1 -> main_head, no merge_parent.
    let feat_head = repo.read_ref(&set_id, "feat").unwrap().unwrap();
    let tip = repo.read_commit(&feat_head).unwrap();
    assert_eq!(tip.message, "comp synth");
    assert!(tip.merge_parent.is_none());
    let mid = repo.read_commit(&tip.parent.unwrap()).unwrap();
    assert_eq!(mid.message, "reverb bass");
    assert_eq!(mid.parent, Some(main_head));

    // Verify rebased `.als` decodes & parses cleanly with all 3 tracks' devices.
    let meta = parse_als(&h.feat_file());
    let tracks = meta.structure.unwrap().tracks;
    assert!(
        tracks
            .iter()
            .find(|t| t.name == "Drums")
            .unwrap()
            .devices
            .iter()
            .any(|d| d.contains("EQ Eight"))
    );
    assert!(
        tracks
            .iter()
            .find(|t| t.name == "Bass")
            .unwrap()
            .devices
            .iter()
            .any(|d| d.contains("Reverb"))
    );
    assert!(
        tracks
            .iter()
            .find(|t| t.name == "Synth")
            .unwrap()
            .devices
            .iter()
            .any(|d| d.contains("Compressor"))
    );
}

#[test]
fn multi_commit_rebase_mid_conflict_abort_and_continue_with_pick() {
    let h = Harness::new(&base_tracks());
    let (set_id, _) = h.init_and_branch_feat();

    // `main` edits Bass (Track 2) with EQ Eight.
    let mut main_tracks = base_tracks();
    main_tracks[1].devices.push(DeviceSpec::Eq8(500.0));
    write_als(&h.main_file(), &main_tracks, 120.0);
    let (c_main, _) = h.run(&["commit", "--no-push", "-m", "main eq bass", SET_NAME]);
    assert_eq!(c_main.code, 0, "{:?}", c_main.refusal);

    // `feat` makes 3 commits:
    //   1. Drums (clean)
    //   2. Bass (conflicts with `main`!)
    //   3. Synth (clean)
    let mut feat_tracks = base_tracks();
    feat_tracks[0].devices.push(DeviceSpec::Compressor(0.4));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    assert_eq!(
        h.run(&["commit", "--no-push", "-m", "feat drums", FEAT_SET_NAME])
            .0
            .code,
        0
    );

    feat_tracks[1].devices.push(DeviceSpec::Reverb(0.55));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    assert_eq!(
        h.run(&["commit", "--no-push", "-m", "feat bass", FEAT_SET_NAME])
            .0
            .code,
        0
    );

    feat_tracks[2].devices.push(DeviceSpec::Eq8(880.0));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    assert_eq!(
        h.run(&["commit", "--no-push", "-m", "feat synth", FEAT_SET_NAME])
            .0
            .code,
        0
    );

    let repo = Repo::open(&h.project, &registry()).unwrap();
    let original_feat_head = repo.read_ref(&set_id, "feat").unwrap().unwrap();
    let original_feat_bytes = fs::read(h.feat_file()).unwrap();

    // Start rebase with explicit `--set` -> stops at step 2/3 on Bass conflict.
    let (paused, paused_json) = h.run_json_any(&["rebase", "main", "--set", FEAT_SET_NAME]);
    assert_eq!(paused.code, 1);
    assert_eq!(paused_json["status"], "conflicts");
    assert_eq!(paused_json["step"], 2);
    assert_eq!(paused_json["total"], 3);
    assert_eq!(paused_json["replayed"].as_array().unwrap().len(), 1);
    assert_eq!(paused_json["remaining"].as_array().unwrap().len(), 1);
    assert_eq!(paused_json["conflicts"][0]["key"], "track:MidiTrack:2");
    assert_eq!(paused_json["conflicts"][0]["trackId"], 2);
    assert_eq!(paused_json["conflicts"][0]["name"], "Bass");
    assert!(paused_json["conflicts"][0]["oursDiff"].is_object());
    assert!(paused_json["conflicts"][0]["theirsDiff"].is_object());

    // First verify `--abort` restores original head & working file verbatim.
    let aborted = h.run_ok_json(&["rebase", "--abort"]);
    assert_eq!(aborted["status"], "aborted");
    assert_eq!(aborted["head"], original_feat_head.to_string());
    assert!(repo.rebase_state().unwrap().is_none());
    assert_eq!(
        repo.read_ref(&set_id, "feat").unwrap(),
        Some(original_feat_head)
    );
    assert_eq!(fs::read(h.feat_file()).unwrap(), original_feat_bytes);

    // Re-run rebase (human text check), then resolve conflict at step 2/3 with `--continue --pick`.
    let (paused_text, _) = h.run(&["rebase", "main"]);
    assert_eq!(paused_text.code, 1);
    assert!(
        paused_text.stdout.contains("step 2/3"),
        "{}",
        paused_text.stdout
    );
    assert!(
        paused_text
            .stdout
            .contains("dit rebase --continue --pick track:MidiTrack:2=ours|theirs"),
        "{}",
        paused_text.stdout
    );

    let finished = h.run_ok_json(&["rebase", "--continue", "--pick", "track:MidiTrack:2=theirs"]);
    assert_eq!(finished["status"], "rebased");
    assert_eq!(finished["total"], 3);
    assert_eq!(finished["replayed"].as_array().unwrap().len(), 3);
    assert!(repo.rebase_state().unwrap().is_none());

    // Verify rebased `.als` has Drums (Compressor), Bass (Reverb from theirs), and Synth (EQ Eight).
    let meta = parse_als(&h.feat_file());
    let tracks = meta.structure.unwrap().tracks;
    assert!(
        tracks
            .iter()
            .find(|t| t.name == "Drums")
            .unwrap()
            .devices
            .iter()
            .any(|d| d.contains("Compressor"))
    );
    assert!(
        tracks
            .iter()
            .find(|t| t.name == "Bass")
            .unwrap()
            .devices
            .iter()
            .any(|d| d.contains("Reverb"))
    );
    assert!(
        tracks
            .iter()
            .find(|t| t.name == "Synth")
            .unwrap()
            .devices
            .iter()
            .any(|d| d.contains("EQ Eight"))
    );
}

// ---------------------------------------------------------------------------
// 6. Live-open refusal (both injected hook and real Ableton Log.txt via binary)
// ---------------------------------------------------------------------------

#[test]
fn live_open_guard_refuses_merge_and_rebase_without_touching_disk() {
    let h = Harness::new(&base_tracks());
    let (set_id, _) = h.init_and_branch_feat();

    let mut feat_tracks = base_tracks();
    feat_tracks[1].devices.push(DeviceSpec::Reverb(0.3));
    write_als(&h.feat_file(), &feat_tracks, 120.0);
    assert_eq!(
        h.run(&["commit", "--no-push", "-m", "feat change", FEAT_SET_NAME])
            .0
            .code,
        0
    );

    let repo = Repo::open(&h.project, &registry()).unwrap();
    let main_head_before = repo.read_ref(&set_id, "main").unwrap().unwrap();
    let main_bytes_before = fs::read(h.main_file()).unwrap();
    let feat_head_before = repo.read_ref(&set_id, "feat").unwrap().unwrap();
    let feat_bytes_before = fs::read(h.feat_file()).unwrap();

    // 1. In-process `Context::is_open` hook refuses `dit merge` and `dit rebase`.
    let always_open = |_: &Path| true;
    let merge_err = h
        .run_with_is_open(&["merge", "feat"], &always_open)
        .unwrap_err();
    assert!(
        merge_err.contains("Ableton Live") && merge_err.contains("Close it"),
        "expected actionable Live-open error, got: {merge_err}"
    );
    assert_eq!(
        repo.read_ref(&set_id, "main").unwrap(),
        Some(main_head_before)
    );
    assert_eq!(fs::read(h.main_file()).unwrap(), main_bytes_before);

    let rebase_err = h
        .run_with_is_open(&["rebase", "main"], &always_open)
        .unwrap_err();
    assert!(
        rebase_err.contains("Ableton Live") && rebase_err.contains("Close it"),
        "expected actionable Live-open error, got: {rebase_err}"
    );
    assert_eq!(
        repo.read_ref(&set_id, "feat").unwrap(),
        Some(feat_head_before)
    );
    assert_eq!(fs::read(h.feat_file()).unwrap(), feat_bytes_before);

    // 2. Real Ableton `Log.txt` detection via `dit` binary (`DIT_HOME` -> `daw.log_open_set`).
    let prefs_dir = live_prefs_dir(&h.home);
    fs::create_dir_all(&prefs_dir).unwrap();
    let open_log = format!(
        "2026-11-29T10:00:00.000000: info: Started: Live 12.4.0 Build: 2026-01-01\n\
         2026-11-29T10:00:01.000000: info: Loading document \"{}\"\n",
        h.main_file().display()
    );
    fs::write(prefs_dir.join("Log.txt"), open_log).unwrap();

    let refused = h.run_bin(&["merge", "feat"]);
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("Ableton Live") && stderr.contains("Close it"),
        "expected actionable Live-open stderr, got: {stderr}"
    );
    assert_eq!(
        repo.read_ref(&set_id, "main").unwrap(),
        Some(main_head_before)
    );
    assert_eq!(fs::read(h.main_file()).unwrap(), main_bytes_before);

    // Once Live exits in `Log.txt`, `dit merge feat` succeeds cleanly.
    let closed_log = format!(
        "2026-11-29T10:00:00.000000: info: Started: Live 12.4.0 Build: 2026-01-01\n\
         2026-11-29T10:00:01.000000: info: Loading document \"{}\"\n\
         2026-11-29T10:05:00.000000: info: Live App: GlobalExit(): Start\n",
        h.main_file().display()
    );
    fs::write(prefs_dir.join("Log.txt"), closed_log).unwrap();

    let ok = h.run_bin(&["merge", "feat", "--json"]);
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let parsed: Value = serde_json::from_slice(&ok.stdout).expect("valid json");
    assert_eq!(parsed["status"], "fast-forward");
}

#[test]
fn live_open_guard_also_refuses_continue_and_abort_for_merge_and_rebase() {
    let (h, _) = setup_conflicted_merge();
    let (paused, _) = h.run_json_any(&["merge", "feat"]);
    assert_eq!(paused.code, 1);

    let always_open = |_: &Path| true;
    for args in [
        &["merge", "--continue", "--pick", "track:MidiTrack:2=ours"][..],
        &["merge", "--abort"][..],
    ] {
        let err = h.run_with_is_open(args, &always_open).unwrap_err();
        assert!(
            err.contains("Ableton Live") && err.contains("Close it"),
            "dit {args:?} expected Live-open error, got: {err}"
        );
    }

    // Abort cleanly once Live closes, then verify rebase --continue / --abort guards too.
    assert_eq!(h.run_ok_json(&["merge", "--abort"])["status"], "aborted");
    let (rebase_paused, _) = h.run_json_any(&["rebase", "main"]);
    assert_eq!(rebase_paused.code, 1);

    for args in [
        &["rebase", "--continue", "--pick", "track:MidiTrack:2=theirs"][..],
        &["rebase", "--abort"][..],
    ] {
        let err = h.run_with_is_open(args, &always_open).unwrap_err();
        assert!(
            err.contains("Ableton Live") && err.contains("Close it"),
            "dit {args:?} expected Live-open error, got: {err}"
        );
    }
}

#[test]
fn rebase_fast_forward_and_up_to_date_outcomes() {
    let h = Harness::new(&base_tracks());
    let (set_id, _) = h.init_and_branch_feat();

    // Advance `main` only -> `dit rebase main` fast-forwards `feat`.
    let mut main_tracks = base_tracks();
    main_tracks[0].devices.push(DeviceSpec::Eq8(250.0));
    write_als(&h.main_file(), &main_tracks, 120.0);
    assert_eq!(
        h.run(&["commit", "--no-push", "-m", "main eq", SET_NAME])
            .0
            .code,
        0
    );

    let repo = Repo::open(&h.project, &registry()).unwrap();
    let main_head = repo.read_ref(&set_id, "main").unwrap().unwrap();

    let ff = h.run_ok_json(&["rebase", "main"]);
    assert_eq!(ff["status"], "fast-forward");
    assert_eq!(ff["head"], main_head.to_string());
    assert_eq!(repo.read_ref(&set_id, "feat").unwrap(), Some(main_head));

    // Re-running `dit rebase main` reports up-to-date.
    let up_to_date = h.run_ok_json(&["rebase", "main"]);
    assert_eq!(up_to_date["status"], "up-to-date");
    assert_eq!(up_to_date["head"], main_head.to_string());
}

#[test]
fn merge_with_invalid_upfront_pick_cleans_up_merge_state() {
    let (h, _) = setup_conflicted_merge();
    let (bad, _) = h.run(&["merge", "feat", "--pick", "track:MidiTrack:999=ours"]);
    assert_eq!(bad.code, 1);
    assert!(
        bad.refusal
            .as_deref()
            .unwrap()
            .contains("track:MidiTrack:999"),
        "{:?}",
        bad.refusal
    );
    let repo = Repo::open(&h.project, &registry()).unwrap();
    assert!(repo.merge_state().unwrap().is_none());
}
