//! Comprehensive 3-way XML merge test suite for `Ableton::merge_documents`.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use dit_core::{Daw, DeepChangeStatus, LeafKind, MergeOutcome, PartKind, TrackKind, TrackPick};
use dit_daw_ableton::Ableton;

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

fn render_device_eq8(id: i64, freq: f64, alloc: &mut PointeeAlloc) -> String {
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

fn render_device_reverb(id: i64, dry_wet: f64, alloc: &mut PointeeAlloc) -> (String, i64) {
    let on_id = alloc.alloc();
    let p_id = alloc.alloc();
    let dw_auto = alloc.alloc();
    let dw_mod = alloc.alloc();
    let xml = format!(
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
    );
    (xml, dw_auto)
}

fn render_device_plugin(
    id: i64,
    name: &str,
    preset_id: i64,
    proc_blob: &str,
    ctrl_blob: &str,
    sidechain_routable_target: Option<&str>,
    alloc: &mut PointeeAlloc,
) -> String {
    let on_id = alloc.alloc();
    let p_id = alloc.alloc();
    let sidechain = match sidechain_routable_target {
        Some(target) => format!(
            concat!(
                "<SideChain><RoutedInput><Routable>\n",
                "<Target Value=\"{target}\" />\n",
                "<UpperDisplayString Value=\"Sidechain\" />\n",
                "<LowerDisplayString Value=\"Post Mixer\" />\n",
                "</Routable></RoutedInput></SideChain>\n",
            ),
            target = target
        ),
        None => String::new(),
    };
    format!(
        concat!(
            "<PluginDevice Id=\"{id}\">\n",
            "{on}",
            "<Pointee Id=\"{p_id}\" />\n",
            "{sidechain}",
            "<PluginDesc><Vst3PluginInfo Id=\"0\">\n",
            "<Name Value=\"{name}\" />\n",
            "<Manufacturer Value=\"TestAudio\" />\n",
            "<Preset><Vst3Preset Id=\"{preset_id}\">\n",
            "<ProcessorState>{proc_blob}</ProcessorState>\n",
            "<ControllerState>{ctrl_blob}</ControllerState>\n",
            "</Vst3Preset></Preset>\n",
            "</Vst3PluginInfo></PluginDesc>\n",
            "</PluginDevice>\n",
        ),
        id = id,
        on = render_bool_param("On", true, on_id),
        p_id = p_id,
        sidechain = sidechain,
        name = name,
        preset_id = preset_id,
        proc_blob = proc_blob,
        ctrl_blob = ctrl_blob,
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

fn render_midi_clip(clip_id: i64, name: &str, note_ids: &[i64]) -> String {
    let mut notes = String::new();
    let max_note = note_ids.iter().copied().max().unwrap_or(0);
    for (idx, &nid) in note_ids.iter().enumerate() {
        let _ = writeln!(
            notes,
            "<MidiNoteEvent Time=\"{idx}\" Duration=\"1\" Velocity=\"100\" IsEnabled=\"true\" NoteId=\"{nid}\" />"
        );
    }
    let next_id = max_note + 1;
    format!(
        concat!(
            "<MidiClip Id=\"{clip_id}\" Time=\"0\">\n",
            "<CurrentStart Value=\"0\" /><CurrentEnd Value=\"4\" />\n",
            "<Name Value=\"{name}\" />\n",
            "<ScrollerTimePreserver><LeftTime Value=\"0\" /><RightTime Value=\"4\" /></ScrollerTimePreserver>\n",
            "<Notes><KeyTracks><KeyTrack Id=\"0\"><Notes>\n{notes}</Notes><MidiKey Value=\"60\" /></KeyTrack></KeyTracks>\n",
            "<PerNoteEventStore><EventLists /></PerNoteEventStore>\n",
            "<NoteIdGenerator><NextId Value=\"{next_id}\" /></NoteIdGenerator>\n",
            "</Notes>\n",
            "</MidiClip>\n",
        ),
        clip_id = clip_id,
        name = name,
        notes = notes,
        next_id = next_id,
    )
}

#[derive(Clone)]
struct TrackSpec {
    kind: TrackKind,
    id: i64,
    name: String,
    effective_name: String,
    color: i64,
    group_id: i64,
    volume: f64,
    pan: f64,
    audio_in: String,
    audio_out: String,
    upper_out: String,
    midi_out: String,
    devices_xml: String,
    clips_xml: String,
    envelopes_xml: String,
    num_scenes: usize,
    num_returns: usize,
    lane_height: i64,
    selected: bool,
    include_live13_targets: bool,
}

impl TrackSpec {
    fn new(kind: TrackKind, id: i64, name: &str) -> Self {
        Self {
            kind,
            id,
            name: name.to_owned(),
            effective_name: name.to_owned(),
            color: 12,
            group_id: -1,
            volume: 0.85,
            pan: 0.0,
            audio_in: "AudioIn/External/S0".to_owned(),
            audio_out: "AudioOut/Master".to_owned(),
            upper_out: "Master".to_owned(),
            midi_out: "MidiOut/None".to_owned(),
            devices_xml: String::new(),
            clips_xml: String::new(),
            envelopes_xml: String::new(),
            num_scenes: 2,
            num_returns: 1,
            lane_height: 68,
            selected: false,
            include_live13_targets: false,
        }
    }
}

fn render_track(spec: &TrackSpec, alloc: &mut PointeeAlloc) -> String {
    let tag = match spec.kind {
        TrackKind::Audio => "AudioTrack",
        TrackKind::Midi => "MidiTrack",
        TrackKind::Group => "GroupTrack",
        TrackKind::Return => "ReturnTrack",
        _ => unreachable!(),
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

    let mut sends = String::new();
    if spec.kind != TrackKind::Return {
        for r in 0..spec.num_returns {
            let sa = alloc.alloc();
            let sm = alloc.alloc();
            let _ = writeln!(
                sends,
                "<TrackSendHolder Id=\"{r}\">{send}<ActiveByUser Value=\"true\" /></TrackSendHolder>",
                send = render_float_param("Send", 0.0003162277571, 0.0003162277571, 1.0, sa, sm)
            );
        }
    }
    let sends_block = if sends.is_empty() {
        "<Sends />\n".to_owned()
    } else {
        format!("<Sends>\n{sends}</Sends>\n")
    };

    let envs_block = if spec.envelopes_xml.is_empty() {
        "<AutomationEnvelopes><Envelopes /></AutomationEnvelopes>\n".to_owned()
    } else {
        format!(
            "<AutomationEnvelopes><Envelopes>\n{}</Envelopes></AutomationEnvelopes>\n",
            spec.envelopes_xml
        )
    };

    // Real Live 13 sequencer modulation targets and MIDI ControllerTargets.0..130.
    let mut extra_seq_targets = String::new();
    if spec.include_live13_targets {
        for target_tag in [
            "VolumeModulationTarget",
            "TranspositionModulationTarget",
            "TransientEnvelopeModulationTarget",
            "GrainSizeModulationTarget",
            "FluxModulationTarget",
            "SampleOffsetModulationTarget",
            "ComplexProFormantsModulationTarget",
            "ComplexProEnvelopeModulationTarget",
        ] {
            let tid = alloc.alloc();
            let _ = writeln!(
                extra_seq_targets,
                "<{target_tag} Id=\"{tid}\"><LockEnvelope Value=\"0\" /></{target_tag}>"
            );
        }
        if spec.kind == TrackKind::Midi {
            extra_seq_targets.push_str("<MidiControllers>\n");
            for i in 0..=130 {
                let cid = alloc.alloc();
                let _ = writeln!(
                    extra_seq_targets,
                    "<ControllerTargets.{i} Id=\"{cid}\"><LockEnvelope Value=\"0\" /></ControllerTargets.{i}>"
                );
            }
            extra_seq_targets.push_str("</MidiControllers>\n");
        }
    }

    let mut slots_block = String::new();
    let mut seq_block = String::new();
    match spec.kind {
        TrackKind::Group => {
            slots_block.push_str("<Slots>\n");
            for s in 0..spec.num_scenes {
                let _ = writeln!(
                    slots_block,
                    "<GroupTrackSlot Id=\"{s}\"><LomId Value=\"0\" /></GroupTrackSlot>"
                );
            }
            slots_block.push_str("</Slots>\n");
            let _ = write!(
                seq_block,
                "<MainSequencer>{on}<Pointee Id=\"{seq_p}\" />\n{extra_seq_targets}</MainSequencer>\n",
                on = render_bool_param("On", true, seq_on),
            );
        }
        TrackKind::Audio | TrackKind::Midi => {
            let mut clip_slots = String::new();
            for s in 0..spec.num_scenes {
                let _ = writeln!(
                    clip_slots,
                    "<ClipSlot Id=\"{s}\"><LomId Value=\"0\" /><ClipSlot><Value /></ClipSlot><HasStop Value=\"true\" /></ClipSlot>"
                );
            }
            let arr_events = if spec.clips_xml.is_empty() {
                "<Events />".to_owned()
            } else {
                format!("<Events>\n{}</Events>", spec.clips_xml)
            };
            let _ = write!(
                seq_block,
                concat!(
                    "<MainSequencer>\n",
                    "{on}",
                    "<Pointee Id=\"{seq_p}\" />\n",
                    "<ClipSlotList>\n{clip_slots}</ClipSlotList>\n",
                    "<ClipTimeable><ArrangerAutomation>{arr_events}</ArrangerAutomation></ClipTimeable>\n",
                    "{extra_seq_targets}",
                    "</MainSequencer>\n",
                ),
                on = render_bool_param("On", true, seq_on),
                seq_p = seq_p,
                clip_slots = clip_slots,
                arr_events = arr_events,
                extra_seq_targets = extra_seq_targets,
            );
        }
        TrackKind::Return => {}
        _ => {}
    }

    let devices_block = if spec.devices_xml.is_empty() {
        "<DeviceChain><Devices /></DeviceChain>\n".to_owned()
    } else {
        format!(
            "<DeviceChain><Devices>\n{}</Devices></DeviceChain>\n",
            spec.devices_xml
        )
    };

    format!(
        concat!(
            "<{tag} Id=\"{id}\">\n",
            "<IsContentSelectedInDocument Value=\"{selected}\" />\n",
            "<Name><EffectiveName Value=\"{eff}\" /><UserName Value=\"{name}\" /></Name>\n",
            "<Color Value=\"{color}\" />\n",
            "{envs_block}",
            "<TrackGroupId Value=\"{gid}\" />\n",
            "{slots_block}",
            "<DeviceChain>\n",
            "<AutomationLanes><AutomationLanes><AutomationLane Id=\"0\"><SelectedEnvelope Value=\"0\" /><LaneHeight Value=\"{lh}\" /></AutomationLane></AutomationLanes></AutomationLanes>\n",
            "<AudioInputRouting><Target Value=\"{ai}\" /><UpperDisplayString Value=\"Ext. In\" /><LowerDisplayString Value=\"1/2\" /></AudioInputRouting>\n",
            "<AudioOutputRouting><Target Value=\"{ao}\" /><UpperDisplayString Value=\"{uo}\" /><LowerDisplayString Value=\"\" /></AudioOutputRouting>\n",
            "<MidiOutputRouting><Target Value=\"{mo}\" /><UpperDisplayString Value=\"None\" /><LowerDisplayString Value=\"\" /></MidiOutputRouting>\n",
            "<Mixer>\n",
            "{mixer_on}",
            "<Pointee Id=\"{mixer_p}\" />\n",
            "{sends_block}",
            "{speaker}",
            "{pan}",
            "{volume}",
            "</Mixer>\n",
            "{seq_block}",
            "{devices_block}",
            "</DeviceChain>\n",
            "</{tag}>\n",
        ),
        tag = tag,
        id = spec.id,
        selected = spec.selected,
        eff = spec.effective_name,
        name = spec.name,
        color = spec.color,
        envs_block = envs_block,
        gid = spec.group_id,
        slots_block = slots_block,
        lh = spec.lane_height,
        ai = spec.audio_in,
        ao = spec.audio_out,
        uo = spec.upper_out,
        mo = spec.midi_out,
        mixer_on = render_bool_param("On", true, mixer_on),
        mixer_p = mixer_p,
        sends_block = sends_block,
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
        seq_block = seq_block,
        devices_block = devices_block,
    )
}

fn render_live_set(
    tempo: f64,
    num_scenes: usize,
    num_returns: usize,
    tracks_xml: &str,
    alloc: &mut PointeeAlloc,
) -> Vec<u8> {
    let main_on = alloc.alloc();
    let main_p = alloc.alloc();
    let tempo_a = alloc.alloc();
    let tempo_m = alloc.alloc();
    let main_vol_a = alloc.alloc();
    let main_vol_m = alloc.alloc();

    let mut sends_pre = String::new();
    for r in 0..num_returns {
        let _ = writeln!(sends_pre, "<SendPreBool Id=\"{r}\" Value=\"false\" />");
    }
    let sends_pre_block = if sends_pre.is_empty() {
        "<SendsPre />\n".to_owned()
    } else {
        format!("<SendsPre>\n{sends_pre}</SendsPre>\n")
    };

    let mut scenes = String::new();
    for s in 0..num_scenes {
        let _ = writeln!(
            scenes,
            "<Scene Id=\"{s}\"><Name Value=\"Scene {s}\" /><Tempo Value=\"120\" /></Scene>"
        );
    }

    let next_pointee = alloc.next;
    format!(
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
            "{sends_pre_block}",
            "<Scenes>\n{scenes}</Scenes>\n",
            "</LiveSet>\n",
            "</Ableton>\n",
        ),
        next_pointee = next_pointee,
        tracks_xml = tracks_xml,
        tempo_env = render_envelope(0, tempo_a, tempo),
        main_on = render_bool_param("On", true, main_on),
        main_p = main_p,
        tempo_param = render_float_param("Tempo", tempo, 20.0, 999.0, tempo_a, tempo_m),
        main_vol = render_float_param("Volume", 1.0, 0.0003162277571, 1.99526238, main_vol_a, main_vol_m),
        sends_pre_block = sends_pre_block,
        scenes = scenes,
    )
    .into_bytes()
}

fn collect_blobs(doc: &[u8]) -> Vec<Vec<u8>> {
    let tree = Ableton.split(doc).unwrap();
    tree.parts
        .iter()
        .flat_map(|p| &p.leaves)
        .filter(|l| l.kind == LeafKind::Blob)
        .map(|l| l.bytes.clone())
        .collect()
}

fn find_track_part_bytes(doc: &[u8], tag: &str, id: &str) -> Vec<u8> {
    let tree = Ableton.split(doc).unwrap();
    let part = tree
        .parts
        .iter()
        .find(|p| {
            p.kind == PartKind::Track
                && p.tag.as_deref() == Some(tag)
                && p.id.as_deref() == Some(id)
        })
        .expect("track part present");
    part.leaves
        .iter()
        .flat_map(|l| l.bytes.iter().copied())
        .collect()
}

#[test]
fn clean_parallel_track_adds_with_full_live13_collisions_routing_and_groups() {
    // Base has GroupTrack 1 + AudioTrack 2 (in Group 1) + ReturnTrack 90.
    let mut alloc = PointeeAlloc::new(100);
    let mut base_group = TrackSpec::new(TrackKind::Group, 1, "Drums");
    base_group.num_returns = 1;
    let mut base_kick = TrackSpec::new(TrackKind::Audio, 2, "Kick");
    base_kick.group_id = 1;
    base_kick.audio_out = "AudioOut/GroupTrack".to_owned();
    base_kick.devices_xml = render_device_plugin(
        2,
        "Pro-Q 4",
        1,
        "01020304AABBCCDD",
        "FFEEDDCC11223344",
        None,
        &mut alloc,
    );
    let base_ret = TrackSpec::new(TrackKind::Return, 90, "A-Reverb");

    let base_group_xml = render_track(&base_group, &mut alloc);
    let base_kick_xml = render_track(&base_kick, &mut alloc);
    let base_ret_xml = render_track(&base_ret, &mut alloc);
    let shared_branch_start = alloc.next;

    let base_doc = render_live_set(
        124.0,
        2,
        1,
        &format!("{base_group_xml}{base_kick_xml}{base_ret_xml}"),
        &mut PointeeAlloc::new(10),
    );
    let base_doc = String::from_utf8(base_doc)
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{shared_branch_start}\" />"),
        )
        .into_bytes();

    // Ours adds MidiTrack 10 (colliding ID & PointeeId range with theirs!) with PluginDevice Id="2"
    // and MIDI clip NoteIds 1..3.
    let mut ours_branch_alloc = PointeeAlloc::new(shared_branch_start);
    let mut ours_lead = TrackSpec::new(TrackKind::Midi, 10, "Ours Lead");
    ours_lead.include_live13_targets = true;
    ours_lead.devices_xml = render_device_plugin(
        2,
        "Serum 2",
        4,
        "DEADBEEF00010203",
        "CAFEBABE04050607",
        None,
        &mut ours_branch_alloc,
    );
    ours_lead.clips_xml = render_midi_clip(0, "Lead Riff", &[1, 2, 3]);
    let ours_lead_xml = render_track(&ours_lead, &mut ours_branch_alloc);
    let ours_doc = render_live_set(
        124.0,
        2,
        1,
        &format!("{base_group_xml}{base_kick_xml}{ours_lead_xml}{base_ret_xml}"),
        &mut PointeeAlloc::new(10),
    );
    let ours_doc = String::from_utf8(ours_doc)
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{}\" />", ours_branch_alloc.next),
        )
        .into_bytes();

    // Theirs adds:
    // - AudioTrack 13 joining existing GroupTrack 1 (must splice contiguously after Kick!)
    // - GroupTrack 10 (COLLIDES with ours MidiTrack 10!)
    // - AudioTrack 11 inside GroupTrack 10, with PluginDevice Id="2" (container-local, NOT remapped!)
    //   + SideChain <Routable><Target Value="AudioIn/Track.12/PostMixer"/> + Reverb automation envelope
    // - MidiTrack 12 inside GroupTrack 10, with AudioOut/Track.10 routing + ControllerTargets.0..130 + Live 13 *ModulationTargets!
    // Starting from the EXACT SAME PointeeId `shared_branch_start` so every PointeeId collides!
    let mut theirs_alloc = PointeeAlloc::new(shared_branch_start);

    let mut theirs_snare = TrackSpec::new(TrackKind::Audio, 13, "Snare");
    theirs_snare.group_id = 1;
    theirs_snare.audio_out = "AudioOut/GroupTrack".to_owned();
    let theirs_snare_xml = render_track(&theirs_snare, &mut theirs_alloc);

    let mut theirs_group = TrackSpec::new(TrackKind::Group, 10, "Synths");
    theirs_group.include_live13_targets = true;
    let theirs_group_xml = render_track(&theirs_group, &mut theirs_alloc);

    let (reverb_xml, reverb_dw_auto) = render_device_reverb(3, 0.4, &mut theirs_alloc);
    let theirs_plugin_xml = render_device_plugin(
        2,
        "Pro-Q 4",
        9,
        "1111222233334444<FakeNestedTag>BLOB</FakeNestedTag>",
        "5555666677778888",
        Some("AudioIn/Track.10/PostMixer"),
        &mut theirs_alloc,
    );
    let mut theirs_pad = TrackSpec::new(TrackKind::Audio, 11, "Pad");
    theirs_pad.group_id = 10;
    theirs_pad.audio_out = "AudioOut/GroupTrack".to_owned();
    theirs_pad.include_live13_targets = true;
    theirs_pad.devices_xml = format!("{theirs_plugin_xml}{reverb_xml}");
    theirs_pad.envelopes_xml = render_envelope(0, reverb_dw_auto, 0.5);
    let theirs_pad_xml = render_track(&theirs_pad, &mut theirs_alloc);

    let mut theirs_arp = TrackSpec::new(TrackKind::Midi, 12, "Arp");
    theirs_arp.group_id = 10;
    theirs_arp.audio_out = "AudioOut/Track.10/TrackIn".to_owned();
    theirs_arp.include_live13_targets = true;
    theirs_arp.clips_xml = render_midi_clip(0, "Arp Pattern", &[1, 2]);
    let theirs_arp_xml = render_track(&theirs_arp, &mut theirs_alloc);

    let theirs_doc = render_live_set(
        124.0,
        2,
        1,
        &format!(
            "{base_group_xml}{base_kick_xml}{theirs_snare_xml}{theirs_group_xml}{theirs_pad_xml}{theirs_arp_xml}{base_ret_xml}"
        ),
        &mut PointeeAlloc::new(10),
    );
    let theirs_doc = String::from_utf8(theirs_doc)
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{}\" />", theirs_alloc.next),
        )
        .into_bytes();

    let outcome = Ableton
        .merge_documents(&base_doc, &ours_doc, &theirs_doc, &BTreeMap::new())
        .expect("merge succeeds");

    let MergeOutcome::Clean { document, report } = outcome else {
        panic!("expected clean merge, got conflicts");
    };

    assert_eq!(
        report.tracks_added_from_theirs,
        vec!["Snare", "Synths", "Pad", "Arp"]
    );
    assert_eq!(report.tracks_kept_from_ours, vec!["Ours Lead"]);

    let merged_str = std::str::from_utf8(&document).unwrap();
    let meta = Ableton.parse(&document).unwrap();
    let tracks = &meta.structure.as_ref().unwrap().tracks;
    let names: Vec<&str> = tracks.iter().map(|t| t.name.as_str()).collect();
    // Group 1 ("Drums") MUST contiguously precede "Kick" AND spliced "Snare"!
    // Newly added GroupTrack ("Synths") MUST contiguously precede "Pad" and "Arp", before ReturnTrack!
    assert_eq!(
        names,
        vec![
            "Drums",
            "Kick",
            "Snare",
            "Ours Lead",
            "Synths",
            "Pad",
            "Arp",
            "A-Reverb",
        ]
    );

    // Synths GroupTrack was remapped from colliding Id=10 -> 91 (max_track_id 90 + 1).
    let synths = tracks.iter().find(|t| t.name == "Synths").unwrap();
    assert_eq!(synths.id, Some(91));
    let pad = tracks.iter().find(|t| t.name == "Pad").unwrap();
    assert_eq!(pad.group_id, Some(91));
    let arp = tracks.iter().find(|t| t.name == "Arp").unwrap();
    assert_eq!(arp.group_id, Some(91));

    // Both track I/O routing AND SideChain <Routable> targeting remapped Track.10 were rewritten to Track.91!
    assert!(merged_str.contains("AudioOut/Track.91/TrackIn"));
    assert!(merged_str.contains("AudioIn/Track.91/PostMixer"));
    assert!(!merged_str.contains("AudioIn/Track.10/PostMixer"));

    // Container-local PluginDevice Id="2" was NOT globally remapped across tracks!
    assert_eq!(merged_str.matches("<PluginDevice Id=\"2\">").count(), 3);

    // Untouched ours tracks (Drums, Kick, Ours Lead, A-Reverb) are byte-for-byte identical!
    assert_eq!(
        find_track_part_bytes(&document, "AudioTrack", "2"),
        find_track_part_bytes(&ours_doc, "AudioTrack", "2")
    );
    assert_eq!(
        find_track_part_bytes(&document, "MidiTrack", "10"),
        find_track_part_bytes(&ours_doc, "MidiTrack", "10")
    );

    // All 6 plugin blobs (2 on Kick, 2 on Ours Lead, 2 on Pad) preserved byte-for-byte verbatim!
    let merged_blobs: HashSet<Vec<u8>> = collect_blobs(&document).into_iter().collect();
    assert_eq!(merged_blobs.len(), 6);
    assert!(merged_blobs.contains(b"01020304AABBCCDD".as_slice()));
    assert!(merged_blobs.contains(b"DEADBEEF00010203".as_slice()));
    assert!(
        merged_blobs.contains(b"1111222233334444<FakeNestedTag>BLOB</FakeNestedTag>".as_slice())
    );
}

#[test]
fn track_modified_on_theirs_only_is_auto_taken_with_pointee_collision_remap() {
    let mut alloc = PointeeAlloc::new(100);
    let bass = TrackSpec::new(TrackKind::Audio, 1, "Bass");
    let synth = TrackSpec::new(TrackKind::Midi, 2, "Synth");
    let ret = TrackSpec::new(TrackKind::Return, 3, "A-Reverb");

    let bass_start = alloc.next;
    let bass_base_xml = render_track(&bass, &mut alloc);
    let synth_start = alloc.next;
    let synth_base_xml = render_track(&synth, &mut alloc);
    let ret_base_xml = render_track(&ret, &mut alloc);
    let branch_start = alloc.next;

    let make_set = |tracks: &str, next_p: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            1,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{next_p}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(
        &format!("{bass_base_xml}{synth_base_xml}{ret_base_xml}"),
        branch_start,
    );

    // Ours modifies Bass (adding EQ Eight starting at `branch_start`).
    let mut ours_alloc = PointeeAlloc::new(branch_start);
    let mut bass_ours = bass.clone();
    bass_ours.devices_xml = render_device_eq8(0, 500.0, &mut ours_alloc);
    let bass_ours_xml = render_track(&bass_ours, &mut PointeeAlloc::new(bass_start));
    let ours = make_set(
        &format!("{bass_ours_xml}{synth_base_xml}{ret_base_xml}"),
        ours_alloc.next,
    );

    // Theirs modifies Synth ONLY (adding Reverb starting at the EXACT SAME `branch_start`, plus
    // an AutomationEnvelope pointing to Reverb DryWet!).
    let mut theirs_alloc = PointeeAlloc::new(branch_start);
    let (reverb_xml, reverb_auto_id) = render_device_reverb(0, 0.35, &mut theirs_alloc);
    let mut synth_theirs = synth.clone();
    synth_theirs.devices_xml = reverb_xml;
    synth_theirs.envelopes_xml = render_envelope(0, reverb_auto_id, 0.35);
    let synth_theirs_xml = render_track(&synth_theirs, &mut PointeeAlloc::new(synth_start));
    let theirs = make_set(
        &format!("{bass_base_xml}{synth_theirs_xml}{ret_base_xml}"),
        theirs_alloc.next,
    );

    let outcome = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap();
    let MergeOutcome::Clean { document, report } = outcome else {
        panic!("expected clean merge");
    };

    assert_eq!(report.tracks_kept_from_ours, vec!["Bass"]);
    assert_eq!(report.tracks_taken_from_theirs, vec!["Synth"]);

    let meta = Ableton.parse(&document).unwrap();
    let tracks = &meta.structure.as_ref().unwrap().tracks;
    assert_eq!(tracks[0].devices, vec!["EQ Eight"]);
    assert_eq!(tracks[1].devices, vec!["Reverb"]);

    // Ours's modified Bass track stays byte-for-byte verbatim!
    assert_eq!(
        find_track_part_bytes(&document, "AudioTrack", "1"),
        find_track_part_bytes(&ours, "AudioTrack", "1")
    );
}

#[test]
fn track_deleted_on_theirs_only_is_auto_removed_and_cleans_orphans() {
    let mut alloc = PointeeAlloc::new(100);
    let group = TrackSpec::new(TrackKind::Group, 1, "Bus");
    let mut child_unchanged = TrackSpec::new(TrackKind::Audio, 2, "Old Child");
    child_unchanged.group_id = 1;
    child_unchanged.audio_out = "AudioOut/GroupTrack".to_owned();
    let mut observer = TrackSpec::new(TrackKind::Audio, 3, "Observer");
    observer.audio_in = "AudioIn/Track.2/PostMixer".to_owned();
    let ret = TrackSpec::new(TrackKind::Return, 4, "A-Reverb");

    let g_xml = render_track(&group, &mut alloc);
    let c_xml = render_track(&child_unchanged, &mut alloc);
    let o_xml = render_track(&observer, &mut alloc);
    let r_xml = render_track(&ret, &mut alloc);
    let next_p = alloc.next;

    let make_set = |tracks: &str, np: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            1,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{np}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{g_xml}{c_xml}{o_xml}{r_xml}"), next_p);

    // Ours adds a new track inside Group 1!
    let mut ours_alloc = PointeeAlloc::new(next_p);
    let mut new_child = TrackSpec::new(TrackKind::Audio, 5, "Ours New Child");
    new_child.group_id = 1;
    new_child.audio_out = "AudioOut/GroupTrack".to_owned();
    let nc_xml = render_track(&new_child, &mut ours_alloc);
    let ours = make_set(
        &format!("{g_xml}{c_xml}{nc_xml}{o_xml}{r_xml}"),
        ours_alloc.next,
    );

    // Theirs deletes Group 1 and Old Child 2.
    let theirs = make_set(&format!("{o_xml}{r_xml}"), next_p);

    let outcome = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap();
    let MergeOutcome::Clean { document, report } = outcome else {
        panic!("expected clean merge");
    };

    assert_eq!(report.tracks_removed_from_theirs, vec!["Bus", "Old Child"]);
    let meta = Ableton.parse(&document).unwrap();
    let tracks = &meta.structure.as_ref().unwrap().tracks;
    let names: Vec<&str> = tracks.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["Ours New Child", "Observer", "A-Reverb"]);

    // Ours New Child had its orphaned TrackGroupId reset to -1 and AudioOut/GroupTrack -> AudioOut/Master.
    assert_eq!(tracks[0].group_id, None);
    let doc_str = std::str::from_utf8(&document).unwrap();
    assert!(!doc_str.contains("AudioOut/GroupTrack"));
    // Observer's dangling AudioIn/Track.2/PostMixer was cleanly reset to AudioIn/None.
    assert!(!doc_str.contains("AudioIn/Track.2"));
    assert!(doc_str.contains("AudioIn/None"));
}

#[test]
fn track_modified_on_both_sides_returns_structured_conflict_and_resolves_with_picks() {
    let mut alloc = PointeeAlloc::new(100);
    let bass_base = TrackSpec::new(TrackKind::Audio, 1, "Bass");
    let ret = TrackSpec::new(TrackKind::Return, 2, "A-Reverb");

    let bass_base_xml = render_track(&bass_base, &mut alloc);
    let ret_xml = render_track(&ret, &mut alloc);
    let branch_start = alloc.next;

    let make_set = |tracks: &str, np: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            1,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{np}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{bass_base_xml}{ret_xml}"), branch_start);

    // Ours adjusts volume + adds EQ Eight.
    let mut ours_alloc = PointeeAlloc::new(branch_start);
    let mut bass_ours = bass_base.clone();
    bass_ours.volume = 0.5;
    bass_ours.devices_xml = render_device_eq8(0, 200.0, &mut ours_alloc);
    let ours = make_set(
        &format!(
            "{}{ret_xml}",
            render_track(&bass_ours, &mut PointeeAlloc::new(100))
        ),
        ours_alloc.next,
    );

    // Theirs adjusts pan + adds Reverb.
    let mut theirs_alloc = PointeeAlloc::new(branch_start);
    let mut bass_theirs = bass_base.clone();
    bass_theirs.pan = 0.5;
    bass_theirs.devices_xml = render_device_reverb(0, 0.25, &mut theirs_alloc).0;
    let theirs = make_set(
        &format!(
            "{}{ret_xml}",
            render_track(&bass_theirs, &mut PointeeAlloc::new(100))
        ),
        theirs_alloc.next,
    );

    // 1. Without picks -> structured conflict with ours_diff and theirs_diff.
    let outcome = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap();
    let MergeOutcome::Conflicts { conflicts, report } = outcome else {
        panic!("expected conflict");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(report.conflicts, conflicts);
    let c = &conflicts[0];
    assert_eq!(c.key, "track:AudioTrack:1");
    assert_eq!(c.track_id, Some(1));
    assert_eq!(c.name, "Bass");
    assert_eq!(c.kind, "audio");
    assert!(!c.ours.deleted);
    assert!(!c.theirs.deleted);
    assert_eq!(c.ours.devices, vec!["EQ Eight"]);
    assert_eq!(c.theirs.devices, vec!["Reverb"]);

    let ours_diff = c.ours_diff.as_ref().expect("ours_diff present");
    assert_eq!(ours_diff.status, DeepChangeStatus::Changed);
    assert!(
        ours_diff
            .mixer
            .as_ref()
            .and_then(|m| m.volume_db.as_ref())
            .is_some()
    );
    assert!(
        ours_diff
            .devices
            .iter()
            .any(|d| d.name == "EQ Eight" && d.status == DeepChangeStatus::Added)
    );

    let theirs_diff = c.theirs_diff.as_ref().expect("theirs_diff present");
    assert_eq!(theirs_diff.status, DeepChangeStatus::Changed);
    assert!(
        theirs_diff
            .mixer
            .as_ref()
            .and_then(|m| m.pan.as_ref())
            .is_some()
    );
    assert!(
        theirs_diff
            .devices
            .iter()
            .any(|d| d.name == "Reverb" && d.status == DeepChangeStatus::Added)
    );

    // 2. Resolve with TrackPick::Ours.
    let picks_ours = BTreeMap::from([(c.key.clone(), TrackPick::Ours)]);
    let MergeOutcome::Clean {
        document: doc_ours,
        report: rep_ours,
    } = Ableton
        .merge_documents(&base, &ours, &theirs, &picks_ours)
        .unwrap()
    else {
        panic!("expected clean merge with Ours pick");
    };
    assert_eq!(rep_ours.tracks_kept_from_ours, vec!["Bass"]);
    let meta_ours = Ableton.parse(&doc_ours).unwrap();
    assert_eq!(
        meta_ours.structure.as_ref().unwrap().tracks[0].devices,
        vec!["EQ Eight"]
    );

    // 3. Resolve with TrackPick::Theirs.
    let picks_theirs = BTreeMap::from([(c.key.clone(), TrackPick::Theirs)]);
    let MergeOutcome::Clean {
        document: doc_theirs,
        report: rep_theirs,
    } = Ableton
        .merge_documents(&base, &ours, &theirs, &picks_theirs)
        .unwrap()
    else {
        panic!("expected clean merge with Theirs pick");
    };
    assert_eq!(rep_theirs.tracks_taken_from_theirs, vec!["Bass"]);
    let meta_theirs = Ableton.parse(&doc_theirs).unwrap();
    assert_eq!(
        meta_theirs.structure.as_ref().unwrap().tracks[0].devices,
        vec!["Reverb"]
    );
}

#[test]
fn modify_delete_conflicts_both_directions_resolve_with_both_picks() {
    let mut alloc = PointeeAlloc::new(100);
    let track_a = TrackSpec::new(TrackKind::Audio, 1, "Track A");
    let track_b = TrackSpec::new(TrackKind::Midi, 2, "Track B");
    let ret = TrackSpec::new(TrackKind::Return, 3, "A-Reverb");

    let a_base_xml = render_track(&track_a, &mut alloc);
    let b_base_xml = render_track(&track_b, &mut alloc);
    let ret_xml = render_track(&ret, &mut alloc);
    let branch_start = alloc.next;

    let make_set = |tracks: &str, np: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            1,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{np}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{a_base_xml}{b_base_xml}{ret_xml}"), branch_start);

    // Ours modifies Track A and deletes Track B.
    let mut ours_alloc = PointeeAlloc::new(branch_start);
    let mut a_ours = track_a.clone();
    a_ours.devices_xml = render_device_eq8(0, 300.0, &mut ours_alloc);
    let a_ours_xml = render_track(&a_ours, &mut PointeeAlloc::new(100));
    let ours = make_set(&format!("{a_ours_xml}{ret_xml}"), ours_alloc.next);

    // Theirs deletes Track A and modifies Track B (preserving Track B's base PointeeIds).
    let mut theirs_alloc = PointeeAlloc::new(branch_start);
    let mut b_theirs = track_b.clone();
    b_theirs.devices_xml = render_device_reverb(0, 0.5, &mut theirs_alloc).0;
    let b_theirs_xml = render_track(&b_theirs, &mut PointeeAlloc::new(111));
    let theirs = make_set(&format!("{b_theirs_xml}{ret_xml}"), theirs_alloc.next);

    let MergeOutcome::Conflicts { conflicts, .. } = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap()
    else {
        panic!("expected two modify/delete conflicts");
    };
    assert_eq!(conflicts.len(), 2);

    // Conflict 0: Track A modified on ours, deleted on theirs.
    assert_eq!(conflicts[0].key, "track:AudioTrack:1");
    assert!(!conflicts[0].ours.deleted);
    assert!(conflicts[0].theirs.deleted);
    assert_eq!(
        conflicts[0].ours_diff.as_ref().unwrap().status,
        DeepChangeStatus::Changed
    );
    assert_eq!(
        conflicts[0].theirs_diff.as_ref().unwrap().status,
        DeepChangeStatus::Removed
    );

    // Conflict 1: Track B deleted on ours, modified on theirs.
    assert_eq!(conflicts[1].key, "track:MidiTrack:2");
    assert!(conflicts[1].ours.deleted);
    assert!(!conflicts[1].theirs.deleted);
    assert_eq!(
        conflicts[1].ours_diff.as_ref().unwrap().status,
        DeepChangeStatus::Removed
    );
    assert_eq!(
        conflicts[1].theirs_diff.as_ref().unwrap().status,
        DeepChangeStatus::Changed
    );

    // Pick Ours for both -> keeps Track A, keeps Track B deleted.
    let pick_both_ours = BTreeMap::from([
        (conflicts[0].key.clone(), TrackPick::Ours),
        (conflicts[1].key.clone(), TrackPick::Ours),
    ]);
    let MergeOutcome::Clean { document: d1, .. } = Ableton
        .merge_documents(&base, &ours, &theirs, &pick_both_ours)
        .unwrap()
    else {
        panic!("expected clean");
    };
    let names1: Vec<String> = Ableton
        .parse(&d1)
        .unwrap()
        .structure
        .unwrap()
        .tracks
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names1, vec!["Track A", "A-Reverb"]);

    // Pick Theirs for both -> removes Track A, restores modified Track B!
    let pick_both_theirs = BTreeMap::from([
        (conflicts[0].key.clone(), TrackPick::Theirs),
        (conflicts[1].key.clone(), TrackPick::Theirs),
    ]);
    let MergeOutcome::Clean { document: d2, .. } = Ableton
        .merge_documents(&base, &ours, &theirs, &pick_both_theirs)
        .unwrap()
    else {
        panic!("expected clean");
    };
    let tracks2 = Ableton.parse(&d2).unwrap().structure.unwrap().tracks;
    assert_eq!(tracks2[0].name, "Track B");
    assert_eq!(tracks2[0].devices, vec!["Reverb"]);
    assert_eq!(tracks2[1].name, "A-Reverb");
}

#[test]
fn volatile_mask_only_edits_on_both_sides_do_not_false_conflict() {
    let make_doc =
        |eff: &str, upper: &str, preset_id: i64, lane_h: i64, selected: bool| -> Vec<u8> {
            let mut alloc = PointeeAlloc::new(100);
            let mut t = TrackSpec::new(TrackKind::Audio, 1, "# Bass");
            t.effective_name = eff.to_owned();
            t.upper_out = upper.to_owned();
            t.lane_height = lane_h;
            t.selected = selected;
            t.devices_xml = render_device_plugin(
                0, "Pro-Q 4", preset_id, "AABBCCDD", "11223344", None, &mut alloc,
            );
            let t_xml = render_track(&t, &mut alloc);
            let r_xml = render_track(
                &TrackSpec::new(TrackKind::Return, 2, "A-Reverb"),
                &mut alloc,
            );
            String::from_utf8(render_live_set(
                120.0,
                2,
                1,
                &format!("{t_xml}{r_xml}"),
                &mut PointeeAlloc::new(10),
            ))
            .unwrap()
            .replace(
                "<NextPointeeId Value=\"16\" />",
                &format!("<NextPointeeId Value=\"{}\" />", alloc.next),
            )
            .into_bytes()
        };

    let base = make_doc("1 Bass", "Master", 1, 68, false);
    let ours = make_doc("2 Bass", "1-Master", 4, 120, true);
    let theirs = make_doc("3 Bass", "2-Master", 9, 44, false);

    let outcome = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap();
    let MergeOutcome::Clean { document, report } = outcome else {
        panic!("volatile mask-only edits must NOT produce conflicts");
    };
    assert!(report.conflicts.is_empty());
    assert!(report.tracks_taken_from_theirs.is_empty());
    // Ours is preserved byte-for-byte!
    assert_eq!(document, ours);
}

#[test]
fn return_track_and_scene_additions_preserve_sends_and_clip_slot_parity() {
    let mut alloc = PointeeAlloc::new(100);
    let base_track = TrackSpec::new(TrackKind::Audio, 1, "Keys");
    let base_group = TrackSpec::new(TrackKind::Group, 2, "Bus");
    let base_ret = TrackSpec::new(TrackKind::Return, 90, "A-Reverb");

    let t_xml = render_track(&base_track, &mut alloc);
    let g_xml = render_track(&base_group, &mut alloc);
    let r_xml = render_track(&base_ret, &mut alloc);
    let branch_start = alloc.next;

    let make_set = |tracks: &str, num_scenes: usize, num_returns: usize, np: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            128.0,
            num_scenes,
            num_returns,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{np}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{t_xml}{g_xml}{r_xml}"), 2, 1, branch_start);
    let ours = base.clone();

    // Theirs adds ReturnTrack 91 ("B-Delay") AND adds a 3rd Scene (num_scenes = 3)!
    let mut theirs_alloc = PointeeAlloc::new(branch_start);
    let mut new_ret = TrackSpec::new(TrackKind::Return, 91, "B-Delay");
    new_ret.num_scenes = 3;
    let new_ret_xml = render_track(&new_ret, &mut theirs_alloc);

    let theirs = make_set(
        &format!("{t_xml}{g_xml}{r_xml}{new_ret_xml}"),
        3,
        2,
        theirs_alloc.next,
    );

    let MergeOutcome::Clean { document, report } = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap()
    else {
        panic!("expected clean merge with reconciled SendsPre/TrackSendHolder and Scenes parity");
    };

    assert_eq!(report.tracks_added_from_theirs, vec!["B-Delay"]);
    let doc_str = std::str::from_utf8(&document).unwrap();
    // 2 ReturnTracks -> 2 SendPreBool entries and 2 TrackSendHolders on each non-return track.
    assert_eq!(doc_str.matches("<SendPreBool ").count(), 2);
    assert_eq!(doc_str.matches("<TrackSendHolder ").count(), 4);
    // 3 Scenes -> 3 ClipSlots on Keys and 3 GroupTrackSlots on Bus!
    assert_eq!(doc_str.matches("<ClipSlot Id=").count(), 3);
    assert_eq!(doc_str.matches("<GroupTrackSlot Id=").count(), 3);
}

#[test]
fn main_track_identical_tempo_bump_auto_merges_and_divergent_tempo_conflicts() {
    let mut alloc = PointeeAlloc::new(100);
    let t_xml = render_track(&TrackSpec::new(TrackKind::Audio, 1, "Audio"), &mut alloc);
    let r_xml = render_track(
        &TrackSpec::new(TrackKind::Return, 2, "A-Reverb"),
        &mut alloc,
    );
    let next_p = alloc.next;

    let make_set = |tempo: f64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            tempo,
            2,
            1,
            &format!("{t_xml}{r_xml}"),
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{next_p}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(100.0);
    let ours_160 = make_set(160.0);
    let theirs_160 = make_set(160.0);
    let theirs_140 = make_set(140.0);

    // Same tempo bump on both sides -> clean auto-merge!
    let MergeOutcome::Clean { document, .. } = Ableton
        .merge_documents(&base, &ours_160, &theirs_160, &BTreeMap::new())
        .unwrap()
    else {
        panic!("identical MainTrack change should auto-merge cleanly");
    };
    assert_eq!(
        Ableton.parse(&document).unwrap().tempo.as_deref(),
        Some("160")
    );

    // Divergent tempo bump -> conflict on section:MainTrack, resolvable via pick!
    let MergeOutcome::Conflicts { conflicts, .. } = Ableton
        .merge_documents(&base, &ours_160, &theirs_140, &BTreeMap::new())
        .unwrap()
    else {
        panic!("divergent MainTrack tempo should conflict");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].key, "section:MainTrack");

    let picks = BTreeMap::from([(conflicts[0].key.clone(), TrackPick::Theirs)]);
    let MergeOutcome::Clean { document, .. } = Ableton
        .merge_documents(&base, &ours_160, &theirs_140, &picks)
        .unwrap()
    else {
        panic!("expected clean merge after picking Theirs on MainTrack");
    };
    assert_eq!(
        Ableton.parse(&document).unwrap().tempo.as_deref(),
        Some("140")
    );
}

#[test]
fn return_track_deletion_reconciles_sends_pre_holders_and_dangling_send_envelopes() {
    let mut alloc = PointeeAlloc::new(100);
    // Base has 2 returns (A-Reverb, B-Delay) and AudioTrack 1 with an AutomationEnvelope on Send 0.
    let mut track = TrackSpec::new(TrackKind::Audio, 1, "Guitar");
    track.num_returns = 2;
    // Track renders: mixer_on(100), mixer_p(101), speaker(102), pan_a(103), pan_m(104),
    // vol_a(105), vol_m(106), seq_on(107), seq_p(108), send0_a(109), send0_m(110), send1_a(111), send1_m(112).
    track.envelopes_xml = render_envelope(0, 109, 0.5);
    let track_xml = render_track(&track, &mut alloc);
    let ret_a = render_track(
        &TrackSpec::new(TrackKind::Return, 90, "A-Reverb"),
        &mut alloc,
    );
    let ret_b = render_track(
        &TrackSpec::new(TrackKind::Return, 91, "B-Delay"),
        &mut alloc,
    );
    let next_p = alloc.next;

    let make_set = |tracks: &str, num_returns: usize| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            num_returns,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{next_p}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{track_xml}{ret_a}{ret_b}"), 2);
    let ours = base.clone();
    // Theirs deletes A-Reverb (return index 0) while leaving Guitar untouched in base's view.
    let theirs = make_set(&format!("{track_xml}{ret_b}"), 1);

    let MergeOutcome::Clean { document, report } = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap()
    else {
        panic!("expected clean merge after ReturnTrack deletion");
    };
    assert_eq!(report.tracks_removed_from_theirs, vec!["A-Reverb"]);
    let doc_str = std::str::from_utf8(&document).unwrap();
    assert_eq!(doc_str.matches("<SendPreBool ").count(), 1);
    assert_eq!(doc_str.matches("<TrackSendHolder Id=\"0\">").count(), 1);
    assert_eq!(doc_str.matches("<TrackSendHolder ").count(), 1);
    // Dangling envelope pointing to deleted Send 0 (PointeeId 109) was stripped!
    assert!(!doc_str.contains("<PointeeId Value=\"109\" />"));
}

#[test]
fn rehoming_existing_track_into_newly_added_colliding_group_preserves_contiguity() {
    let mut alloc = PointeeAlloc::new(100);
    let t1 = TrackSpec::new(TrackKind::Audio, 1, "Kick");
    let t2 = TrackSpec::new(TrackKind::Audio, 2, "Snare");
    let ret = TrackSpec::new(TrackKind::Return, 90, "A-Reverb");

    let t1_xml = render_track(&t1, &mut alloc);
    let t2_start = alloc.next;
    let t2_xml = render_track(&t2, &mut alloc);
    let ret_xml = render_track(&ret, &mut alloc);
    let branch_start = alloc.next;

    let make_set = |tracks: &str, np: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            1,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{np}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{t1_xml}{t2_xml}{ret_xml}"), branch_start);

    // Ours adds MidiTrack 3 ("Lead").
    let mut ours_alloc = PointeeAlloc::new(branch_start);
    let ours_lead_xml = render_track(&TrackSpec::new(TrackKind::Midi, 3, "Lead"), &mut ours_alloc);
    let ours = make_set(
        &format!("{t1_xml}{t2_xml}{ours_lead_xml}{ret_xml}"),
        ours_alloc.next,
    );

    // Theirs adds GroupTrack 3 ("Perc Bus" — colliding ID 3!) AND moves Snare (Id=2) into GroupTrack 3!
    let mut theirs_alloc = PointeeAlloc::new(branch_start);
    let mut group_theirs = TrackSpec::new(TrackKind::Group, 3, "Perc Bus");
    group_theirs.include_live13_targets = true;
    let group_xml = render_track(&group_theirs, &mut theirs_alloc);
    let mut t2_theirs = t2.clone();
    t2_theirs.group_id = 3;
    t2_theirs.audio_out = "AudioOut/GroupTrack".to_owned();
    let t2_theirs_xml = render_track(&t2_theirs, &mut PointeeAlloc::new(t2_start));
    let theirs = make_set(
        &format!("{t1_xml}{group_xml}{t2_theirs_xml}{ret_xml}"),
        theirs_alloc.next.max(50000),
    );

    let MergeOutcome::Clean { document, report } = Ableton
        .merge_documents(&base, &ours, &theirs, &BTreeMap::new())
        .unwrap()
    else {
        panic!("expected clean merge");
    };
    assert_eq!(report.tracks_added_from_theirs, vec!["Perc Bus"]);
    assert_eq!(report.tracks_taken_from_theirs, vec!["Snare"]);

    let meta = Ableton.parse(&document).unwrap();
    let tracks = &meta.structure.as_ref().unwrap().tracks;
    let names: Vec<&str> = tracks.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["Kick", "Lead", "Perc Bus", "Snare", "A-Reverb"]);

    // Perc Bus remapped 3 -> 91, Snare re-homed right after Perc Bus with group_id == 91!
    assert_eq!(tracks[2].id, Some(91));
    assert_eq!(tracks[3].group_id, Some(91));

    // Header NextPointeeId respected theirs's higher floor (50000) and advanced strictly past all remapped PointeeIds!
    let doc_str = std::str::from_utf8(&document).unwrap();
    let marker = "<NextPointeeId Value=\"";
    let start = doc_str.find(marker).expect("NextPointeeId present") + marker.len();
    let end = doc_str[start..].find('"').unwrap() + start;
    let merged_next_pointee: i64 = doc_str[start..end].parse().unwrap();
    assert!(
        merged_next_pointee > 50000,
        "expected NextPointeeId > 50000, got {merged_next_pointee}"
    );
}

#[test]
fn restoring_deleted_track_when_ours_reused_numeric_id_renumbers_cleanly() {
    let mut alloc = PointeeAlloc::new(100);
    let t1 = TrackSpec::new(TrackKind::Midi, 5, "Old Midi");
    let ret = TrackSpec::new(TrackKind::Return, 6, "A-Reverb");

    let t1_start = alloc.next;
    let t1_xml = render_track(&t1, &mut alloc);
    let ret_xml = render_track(&ret, &mut alloc);
    let branch_start = alloc.next;

    let make_set = |tracks: &str, np: i64| -> Vec<u8> {
        String::from_utf8(render_live_set(
            120.0,
            2,
            1,
            tracks,
            &mut PointeeAlloc::new(10),
        ))
        .unwrap()
        .replace(
            "<NextPointeeId Value=\"16\" />",
            &format!("<NextPointeeId Value=\"{np}\" />"),
        )
        .into_bytes()
    };

    let base = make_set(&format!("{t1_xml}{ret_xml}"), branch_start);

    // Ours deletes MidiTrack 5 and adds a brand-new AudioTrack reusing numeric Id=5!
    let mut ours_alloc = PointeeAlloc::new(branch_start);
    let ours_new = render_track(
        &TrackSpec::new(TrackKind::Audio, 5, "New Audio"),
        &mut ours_alloc,
    );
    let ours = make_set(&format!("{ours_new}{ret_xml}"), ours_alloc.next);

    // Theirs modifies MidiTrack 5 (adds Reverb).
    let mut theirs_alloc = PointeeAlloc::new(branch_start);
    let mut t1_theirs = t1.clone();
    t1_theirs.devices_xml = render_device_reverb(0, 0.4, &mut theirs_alloc).0;
    let t1_theirs_xml = render_track(&t1_theirs, &mut PointeeAlloc::new(t1_start));
    let theirs = make_set(&format!("{t1_theirs_xml}{ret_xml}"), theirs_alloc.next);

    let picks = BTreeMap::from([("track:MidiTrack:5".to_owned(), TrackPick::Theirs)]);
    let MergeOutcome::Clean { document, .. } = Ableton
        .merge_documents(&base, &ours, &theirs, &picks)
        .unwrap()
    else {
        panic!("expected clean merge with Theirs pick");
    };

    let tracks = Ableton.parse(&document).unwrap().structure.unwrap().tracks;
    assert_eq!(tracks.len(), 3);
    assert_eq!(tracks[0].name, "New Audio");
    assert_eq!(tracks[0].id, Some(5));
    assert_eq!(tracks[1].name, "Old Midi");
    assert_eq!(tracks[1].id, Some(7));
    assert_eq!(tracks[1].devices, vec!["Reverb"]);
    assert_eq!(tracks[2].name, "A-Reverb");
}
