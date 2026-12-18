//! End-to-end regression tests for diff-time plugin blob normalization through `Repo` and `Ableton`.

#![cfg(all(feature = "gzip", feature = "zstd"))]

use std::fs;
use std::path::Path;

use dit_core::{CommitKind, Daw, Repo, RepoError};
use dit_daw_ableton::Ableton;

fn make_xfer_au_buffer_hex(hash: &str, lfo_phase: f32, cutoff: f32) -> String {
    let mut cbor = Vec::new();
    cbor.push(0xa2);
    cbor.extend_from_slice(b"\x69lfophasor");
    cbor.push(0xfa);
    cbor.extend_from_slice(&lfo_phase.to_be_bytes());
    cbor.extend_from_slice(b"\x66cutoff");
    cbor.push(0xfa);
    cbor.extend_from_slice(&cutoff.to_be_bytes());

    let compressed = zstd::bulk::compress(&cbor, 3).unwrap();
    let header =
        format!(r#"{{"component":"processor","hash":"{hash}","product":"Serum2","version":11.0}}"#);
    let mut proc = Vec::new();
    proc.extend_from_slice(b"XferJson");
    proc.extend_from_slice(&(header.len() as u64).to_le_bytes());
    proc.extend_from_slice(header.as_bytes());
    proc.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
    proc.extend_from_slice(&compressed);

    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\"><dict>\
         <key>Processor State</key><data>{}</data>\
         <key>name</key><string>Serum 2</string>\
         </dict></plist>",
        encode_base64(&proc)
    );
    hex::encode_upper(plist.as_bytes())
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn build_als_xml(serum_hex: &str, proq_controller_hex: &str, volume: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="12.0_12120" Creator="Ableton Live 12.1">
  <LiveSet>
    <Tracks>
      <MidiTrack Id="1">
        <Name><EffectiveName Value="1-Serum 2" /><UserName Value="" /></Name>
        <DeviceChain>
          <Mixer><Volume><Manual Value="{volume}" /></Volume></Mixer>
          <DeviceChain><Devices>
            <AuPluginDevice Id="10">
              <PluginDesc><AuPluginInfo Id="0"><Name Value="Serum 2" /></AuPluginInfo></PluginDesc>
              <Preset><AuPreset Id="0"><Buffer>{serum_hex}</Buffer></AuPreset></Preset>
            </AuPluginDevice>
            <PluginDevice Id="11">
              <PluginDesc><Vst3PluginInfo Id="0"><Name Value="FabFilter Pro-Q 4" />
                <Preset><Vst3Preset Id="0">
                  <ProcessorState>465134700001</ProcessorState>
                  <ControllerState>{proq_controller_hex}</ControllerState>
                </Vst3Preset></Preset>
              </Vst3PluginInfo></PluginDesc>
            </PluginDevice>
          </Devices></DeviceChain>
        </DeviceChain>
      </MidiTrack>
    </Tracks>
  </LiveSet>
</Ableton>
"#
    )
    .into_bytes()
}

fn write_als(path: &Path, xml: &[u8]) {
    let gz = Ableton.encode(xml).unwrap();
    fs::write(path, gz).unwrap();
}

#[test]
fn volatile_plugin_blob_churn_is_view_only_and_nothing_to_commit_while_storage_stays_byte_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("Synth Project");
    fs::create_dir_all(project.join("Ableton Project Info")).unwrap();
    let set_path = project.join("Synth.als");

    let xml_v1 = build_als_xml(
        &make_xfer_au_buffer_hex("aaaa1111", 0.15, 0.5),
        &hex::encode_upper(b"FQ4p\x001-Serum 2"),
        "1.0",
    );
    write_als(&set_path, &xml_v1);

    let repo = Repo::init(&project, &Ableton).unwrap();
    let save1_id = repo.record_save(&set_path).unwrap().unwrap();
    let set_id = repo.sets().unwrap().into_keys().next().unwrap();
    repo.commit(&set_id, "main", "initial", "ada", CommitKind::User)
        .unwrap();

    // Save 2: only volatile Serum 2 LFO phase + Pro-Q 4 ControllerState changed.
    let xml_v2 = build_als_xml(
        &make_xfer_au_buffer_hex("bbbb2222", 0.87, 0.5),
        &hex::encode_upper(b"FQ4p\x002-Serum 2"),
        "1.0",
    );
    assert_ne!(xml_v1, xml_v2);
    write_als(&set_path, &xml_v2);

    let save2_id = repo.record_save(&set_path).unwrap().unwrap();
    let save1 = repo.read_save(&save1_id).unwrap();
    let save2 = repo.read_save(&save2_id).unwrap();

    // Normalized diff, view_only, working_changed, commit refusal, and deep_diff all stay quiet.
    assert!(save2.view_only, "volatile-only blob save must be view_only");
    assert!(!repo.working_changed(&set_id, "main").unwrap());
    assert!(matches!(
        repo.commit(&set_id, "main", "nope", "ada", CommitKind::User),
        Err(RepoError::NothingToCommit { .. })
    ));
    let summary = repo.diff(&save1, &save2).unwrap();
    assert!(summary.tracks_changed.is_empty(), "{summary:?}");
    let detailed = repo.describe_diff(&save1, &save2).unwrap();
    assert!(detailed.is_empty(), "{detailed:?}");
    let deep = repo.deep_diff(&save1, &save2).unwrap();
    assert!(deep.tracks.is_empty(), "{deep:?}");

    // Storage remains strictly byte-exact for both saves.
    assert_eq!(repo.materialise_xml(&save1).unwrap(), xml_v1);
    assert_eq!(repo.materialise_xml(&save2).unwrap(), xml_v2);

    // Save 3: real Serum 2 cutoff change inside the blob still registers as a changed track.
    let xml_v3 = build_als_xml(
        &make_xfer_au_buffer_hex("cccc3333", 0.42, 0.85),
        &hex::encode_upper(b"FQ4p\x002-Serum 2"),
        "1.0",
    );
    write_als(&set_path, &xml_v3);
    let save3_id = repo.record_save(&set_path).unwrap().unwrap();
    let save3 = repo.read_save(&save3_id).unwrap();

    assert!(!save3.view_only);
    assert!(repo.working_changed(&set_id, "main").unwrap());
    let summary3 = repo.diff(&save1, &save3).unwrap();
    assert_eq!(summary3.tracks_changed, vec!["1-Serum 2"]);
    let detailed3 = repo.describe_diff(&save1, &save3).unwrap();
    assert_eq!(detailed3.tracks_changed.len(), 1);
    assert!(detailed3.tracks_changed[0].is_blob_only());
    assert_eq!(
        detailed3.tracks_changed[0].blob_only_plugins,
        vec!["Serum 2"]
    );
    assert_eq!(repo.materialise_xml(&save3).unwrap(), xml_v3);
}
