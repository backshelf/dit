//! Comprehensive unit and synthetic `.als` fixture tests for the `als` crate.

use std::path::Path;

use als::ir::{
    AlsAutomationEvent, AlsClipKind, AlsDevice, AlsDevicePathSegment, AlsMixerParam,
    AlsMonitoringMode, AlsPanMode, AlsParamValue, AlsPointeeKind, AlsRackKind, AlsSampleKind,
    AlsTimeSignature, AlsTrackKind, AlsWarpMode,
};
use als::{parse_bytes, summarize};

#[test]
fn parses_live_10_schema_variants_master_color_index_and_relative_path_elements() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="10.1_434" Creator="Ableton Live 10.1.30">
  <LiveSet>
    <ScaleInformation>
      <RootNote Value="9" />
      <Name Value="Minor" />
    </ScaleInformation>
    <Tracks>
      <AudioTrack Id="1">
        <Name><EffectiveName Value="Drums" /><UserName Value="" /></Name>
        <ColorIndex Value="154" />
        <TrackGroupId Value="-1" />
        <DeviceChain>
          <MainSequencer>
            <Sample>
              <ArrangerAutomation>
                <Events>
                  <AudioClip Id="10" Time="0">
                    <CurrentStart Value="0" />
                    <CurrentEnd Value="4" />
                    <Name Value="Kick Loop" />
                    <ColorIndex Value="287" />
                    <SampleRef>
                      <FileRef>
                        <HasRelativePath Value="true" />
                        <RelativePathType Value="3" />
                        <RelativePath>
                          <RelativePathElement Id="0" Dir="Samples" />
                          <RelativePathElement Id="1" Dir="Imported" />
                        </RelativePath>
                        <Name Value="kick.wav" />
                        <OriginalFileSize Value="44100" />
                        <OriginalCrc Value="123456" />
                      </FileRef>
                      <SourceContext>
                        <SourceContext Id="0">
                          <OriginalFileRef>
                            <FileRef>
                              <Path Value="/stale/ignored.wav" />
                            </FileRef>
                          </OriginalFileRef>
                        </SourceContext>
                      </SourceContext>
                    </SampleRef>
                  </AudioClip>
                </Events>
              </ArrangerAutomation>
            </Sample>
          </MainSequencer>
        </DeviceChain>
      </AudioTrack>
    </Tracks>
    <MasterTrack>
      <DeviceChain>
        <Mixer>
          <Tempo><Manual Value="124.5" /></Tempo>
          <TimeSignature>
            <Numerator Value="7" />
            <Denominator Value="8" />
          </TimeSignature>
        </Mixer>
      </DeviceChain>
    </MasterTrack>
  </LiveSet>
</Ableton>"#;

    let set = parse_bytes(xml.as_bytes()).expect("live 10 parse");
    assert_eq!(set.live_major, Some(10));
    assert!((set.tempo_manual - 124.5).abs() < 1e-9);
    assert_eq!(
        set.time_signature_manual,
        Some(AlsTimeSignature {
            numerator: 7,
            denominator: 8,
        })
    );
    let scale = set.global_scale.as_ref().expect("scale");
    assert_eq!(scale.root, 9);
    assert_eq!(scale.root_name, "A");
    assert_eq!(scale.name, "Minor");

    assert_eq!(set.tracks.len(), 1);
    let trk = &set.tracks[0];
    assert_eq!(trk.color_index, Some(14)); // 154 - 140
    assert_eq!(trk.audio_clips.len(), 1);
    let clip = &trk.audio_clips[0];
    assert_eq!(clip.color_index, Some(69)); // 287 - 218
    let fr = clip.file_ref.as_ref().expect("file_ref");
    assert_eq!(
        fr.relative_path.as_deref(),
        Some("Samples/Imported/kick.wav")
    );
    assert_eq!(fr.kind(), AlsSampleKind::Project);
    assert_eq!(fr.original_file_size, Some(44100));
    assert_eq!(fr.original_crc, Some(123456));
    assert_eq!(fr.path, None); // SourceContext did not leak
}

#[test]
fn parses_full_arrangement_tracks_clips_warp_mpe_automation_and_forward_pointees() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="12.0_12300" Creator="Ableton Live 12.3">
  <LiveSet>
    <ScaleInformation><Root Value="1" /><Name Value="0" /></ScaleInformation>
    <InKey Value="true" />
    <Transport>
      <LoopOn Value="true" />
      <LoopStart Value="16" />
      <LoopLength Value="32" />
    </Transport>
    <Locators>
      <Locators>
        <Locator Id="1"><Time Value="64" /><Name Value="Chorus" /></Locator>
        <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
      </Locators>
    </Locators>
    <GroovePool>
      <Grooves>
        <Groove Id="0">
          <Name Value="Swing 16ths 59" />
          <Grid Value="3" />
          <QuantizationAmount Value="10" />
          <TimingAmount Value="100" />
          <RandomAmount Value="5" />
          <VelocityAmount Value="25" />
        </Groove>
      </Grooves>
    </GroovePool>
    <Tracks>
      <GroupTrack Id="10">
        <Name><EffectiveName Value="DRUMS" /></Name>
        <Color Value="14" />
        <TrackGroupId Value="-1" />
        <TrackUnfolded Value="false" />
        <DeviceChain>
          <AudioOutputRouting><Target Value="AudioOut/Main" /></AudioOutputRouting>
          <Mixer>
            <Volume><Manual Value="0.85" /></Volume>
            <PanMode Value="1" />
            <SplitStereoPanL><Manual Value="-0.75" /></SplitStereoPanL>
            <SplitStereoPanR><Manual Value="0.8" /></SplitStereoPanR>
            <Speaker><Manual Value="false" /></Speaker>
            <SoloSink Value="true" />
          </Mixer>
        </DeviceChain>
      </GroupTrack>
      <AudioTrack Id="11">
        <Name><EffectiveName Value="Kick" /></Name>
        <Color Value="20" />
        <TrackGroupId Value="10" />
        <Freeze Value="true" />
        <TrackDelay><Value Value="-50" /><IsValueSampleBased Value="false" /></TrackDelay>
        <AutomationEnvelopes>
          <Envelopes>
            <AutomationEnvelope Id="0">
              <EnvelopeTarget><PointeeId Value="5001" /></EnvelopeTarget>
              <Automation>
                <Events>
                  <BoolEvent Id="0" Time="-63072000" Value="true" />
                  <BoolEvent Id="1" Time="16" Value="false" />
                </Events>
              </Automation>
            </AutomationEnvelope>
            <AutomationEnvelope Id="1">
              <EnvelopeTarget><PointeeId Value="5002" /></EnvelopeTarget>
              <Automation>
                <Events>
                  <FloatEvent Id="0" Time="0" Value="200" CurveControl1X="0.25" CurveControl1Y="0.75" CurveControl2X="0.75" CurveControl2Y="0.25" />
                  <FloatEvent Id="1" Time="8" Value="4000" />
                </Events>
              </Automation>
            </AutomationEnvelope>
          </Envelopes>
        </AutomationEnvelopes>
        <TakeLanes>
          <AreTakeLanesFolded Value="false" />
          <TakeLanes>
            <TakeLane Id="0">
              <Name Value="Take 1" />
              <ClipAutomation>
                <Events>
                  <AudioClip Id="99" Time="0">
                    <CurrentStart Value="0" />
                    <CurrentEnd Value="4" />
                    <Name Value="Kick Take 1" />
                  </AudioClip>
                </Events>
              </ClipAutomation>
            </TakeLane>
          </TakeLanes>
        </TakeLanes>
        <DeviceChain>
          <AudioInputRouting><Target Value="AudioIn/External/S0" /></AudioInputRouting>
          <AudioOutputRouting><Target Value="AudioOut/GroupTrack" /></AudioOutputRouting>
          <Mixer>
            <Volume><Manual Value="1.0" /></Volume>
            <Speaker><Manual Value="true" /><AutomationTarget Id="5001" /></Speaker>
            <Sends>
              <TrackSendHolder Id="0">
                <Send><Manual Value="0.5" /><AutomationTarget Id="5003" /></Send>
              </TrackSendHolder>
            </Sends>
          </Mixer>
          <MainSequencer>
            <MonitoringEnum Value="0" />
            <TranspositionModulationTarget Id="5010" />
            <ClipSlotList>
              <ClipSlot Id="0">
                <ClipSlot><Value><AudioClip Id="777"><Name Value="Session Kick" /></AudioClip></Value></ClipSlot>
              </ClipSlot>
            </ClipSlotList>
            <Sample>
              <ArrangerAutomation>
                <Events>
                  <AudioClip Id="1" Time="4">
                    <CurrentStart Value="4" />
                    <CurrentEnd Value="12" />
                    <Name Value="Kick Main" />
                    <Disabled Value="false" />
                    <IsWarped Value="true" />
                    <WarpMode Value="6" />
                    <ComplexProFormants Value="85" />
                    <ComplexProEnvelope Value="128" />
                    <PitchCoarse Value="3" />
                    <PitchFine Value="-12.5" />
                    <SampleVolume Value="0.7" />
                    <Fade Value="true" />
                    <TakeId Value="2" />
                    <GrooveSettings><GrooveId Value="0" /></GrooveSettings>
                    <Loop>
                      <LoopOn Value="true" />
                      <LoopStart Value="0" />
                      <LoopEnd Value="4" />
                      <StartRelative Value="1" />
                      <OutMarker Value="8" />
                    </Loop>
                    <Fades>
                      <FadeInLength Value="0.25" />
                      <FadeOutLength Value="0.5" />
                      <FadeInCurveSkew Value="0.2" />
                      <FadeInCurveSlope Value="-0.1" />
                      <FadeOutCurveSkew Value="0" />
                      <FadeOutCurveSlope Value="0.3" />
                      <CrossfadeInState Value="1" />
                    </Fades>
                    <WarpMarkers>
                      <WarpMarker Id="0" SecTime="0" BeatTime="0" />
                      <WarpMarker Id="1" SecTime="2.0" BeatTime="4.0" />
                    </WarpMarkers>
                    <Envelopes>
                      <Envelopes>
                        <ClipEnvelope Id="0">
                          <EnvelopeTarget><PointeeId Value="5010" /></EnvelopeTarget>
                          <Automation>
                            <Events>
                              <FloatEvent Id="0" Time="0" Value="0" />
                              <FloatEvent Id="1" Time="4" Value="12" />
                            </Events>
                          </Automation>
                        </ClipEnvelope>
                      </Envelopes>
                    </Envelopes>
                    <SampleRef>
                      <FileRef>
                        <RelativePathType Value="3" />
                        <RelativePath Value="Samples/Recorded/kick.wav" />
                        <Path Value="/audio/Project/Samples/Recorded/kick.wav" />
                        <LivePackName Value="Core Library" />
                      </FileRef>
                    </SampleRef>
                  </AudioClip>
                </Events>
              </ArrangerAutomation>
            </Sample>
          </MainSequencer>
          <FreezeSequencer>
            <Sample>
              <ArrangerAutomation>
                <Events>
                  <AudioClip Id="200" Time="4">
                    <CurrentStart Value="4" />
                    <CurrentEnd Value="12" />
                    <Name Value="Frozen Kick" />
                    <SampleRef>
                      <FileRef>
                        <RelativePathType Value="3" />
                        <RelativePath Value="Samples/Processed/Freeze/kick.wav" />
                      </FileRef>
                    </SampleRef>
                  </AudioClip>
                </Events>
              </ArrangerAutomation>
            </Sample>
          </FreezeSequencer>
          <DeviceChain>
            <Devices>
              <AutoFilter2 Id="0">
                <On><Manual Value="true" /><AutomationTarget Id="5004" /></On>
                <Filter_Frequency>
                  <Manual Value="1200.5" />
                  <AutomationTarget Id="5002" />
                </Filter_Frequency>
                <FilterType Value="2" />
                <SideChain>
                  <OnOff><Manual Value="true" /></OnOff>
                  <RoutedInput>
                    <Routable>
                      <Target Value="AudioIn/Track.10/PostFxOut" />
                      <UpperDisplayString Value="DRUMS" />
                    </Routable>
                  </RoutedInput>
                </SideChain>
              </AutoFilter2>
            </Devices>
          </DeviceChain>
        </DeviceChain>
      </AudioTrack>
      <MidiTrack Id="12">
        <Name><EffectiveName Value="Lead" /></Name>
        <DeviceChain>
          <MidiOutputRouting><Target Value="MidiOut/Track.11/DeviceIn.0.0" /></MidiOutputRouting>
          <MainSequencer>
            <MidiControllers>
              <ControllerTargets.1 Id="6001" />
            </MidiControllers>
            <ClipTimeable>
              <ArrangerAutomation>
                <Events>
                  <MidiClip Id="5" Time="0">
                    <CurrentStart Value="0" />
                    <CurrentEnd Value="8" />
                    <Name Value="Lead Line" />
                    <BankSelectCoarse Value="2" />
                    <BankSelectFine Value="4" />
                    <ProgramChange Value="17" />
                    <Notes>
                      <KeyTracks>
                        <KeyTrack Id="0">
                          <Notes>
                            <MidiNoteEvent Time="0" Duration="1.5" Velocity="110" OffVelocity="32" VelocityDeviation="-10" Probability="0.75" IsEnabled="true" NoteId="10" />
                            <MidiNoteEvent Time="2" Duration="1" Velocity="90" IsEnabled="false" NoteId="11" />
                          </Notes>
                          <MidiKey Value="64" />
                        </KeyTrack>
                      </KeyTracks>
                      <PerNoteEventStore>
                        <EventLists>
                          <PerNoteEventList Id="0" NoteId="10" CC="-2">
                            <Events>
                              <PerNoteEvent TimeOffset="0.5" Value="256.5" />
                            </Events>
                          </PerNoteEventList>
                        </EventLists>
                      </PerNoteEventStore>
                    </Notes>
                    <Envelopes>
                      <Envelopes>
                        <ClipEnvelope Id="0">
                          <EnvelopeTarget><PointeeId Value="6001" /></EnvelopeTarget>
                          <Automation>
                            <Events>
                              <FloatEvent Id="0" Time="0" Value="0.2" />
                              <FloatEvent Id="1" Time="4" Value="0.9" />
                            </Events>
                          </Automation>
                        </ClipEnvelope>
                      </Envelopes>
                    </Envelopes>
                  </MidiClip>
                </Events>
              </ArrangerAutomation>
            </ClipTimeable>
          </MainSequencer>
        </DeviceChain>
      </MidiTrack>
      <ReturnTrack Id="13">
        <Name><EffectiveName Value="A Reverb" /></Name>
      </ReturnTrack>
    </Tracks>
    <SendsPre>
      <SendPreBool Id="0" Value="true" />
    </SendsPre>
    <MainTrack>
      <AutomationEnvelopes>
        <Envelopes>
          <AutomationEnvelope Id="0">
            <EnvelopeTarget><PointeeId Value="9001" /></EnvelopeTarget>
            <Automation>
              <Events>
                <FloatEvent Id="0" Time="-63072000" Value="128" />
                <FloatEvent Id="1" Time="32" Value="134" />
              </Events>
            </Automation>
          </AutomationEnvelope>
          <AutomationEnvelope Id="1">
            <EnvelopeTarget><PointeeId Value="9002" /></EnvelopeTarget>
            <Automation>
              <Events>
                <EnumEvent Id="0" Time="-63072000" Value="201" />
                <EnumEvent Id="1" Time="32" Value="302" />
              </Events>
            </Automation>
          </AutomationEnvelope>
        </Envelopes>
      </AutomationEnvelopes>
      <DeviceChain>
        <Mixer>
          <Tempo><Manual Value="128" /><AutomationTarget Id="9001" /></Tempo>
          <TimeSignature><Manual Value="201" /><AutomationTarget Id="9002" /></TimeSignature>
          <GlobalGrooveAmount><Manual Value="85" /><AutomationTarget Id="9003" /></GlobalGrooveAmount>
        </Mixer>
      </DeviceChain>
    </MainTrack>
  </LiveSet>
</Ableton>"#;

    let set = parse_bytes(xml.as_bytes()).expect("full set parse");
    assert_eq!(set.live_major, Some(12));
    assert!(set.in_key);
    assert_eq!(
        set.global_scale.as_ref().map(|s| s.name.as_str()),
        Some("Major")
    );
    assert_eq!(set.locators.len(), 2);
    assert_eq!(set.locators[0].name, "Intro");
    assert_eq!(set.locators[1].name, "Chorus");
    assert!(set.arrangement_loop.on);
    assert!((set.arrangement_loop.start - 16.0).abs() < 1e-9);
    assert!((set.arrangement_loop.length - 32.0).abs() < 1e-9);
    assert!((set.global_groove_amount - 85.0).abs() < 1e-9);
    assert_eq!(set.groove_pool.len(), 1);
    assert_eq!(set.groove_pool[0].name, "Swing 16ths 59");

    // Pass-2 tempo & time signature envelopes resolved via forward pointees!
    assert_eq!(set.tempo_envelope.len(), 2);
    assert!((set.tempo_envelope[1].value - 134.0).abs() < 1e-9);
    assert_eq!(set.time_sig_envelope.len(), 2);
    assert_eq!(set.time_sig_envelope[1].value, 302);
    assert_eq!(
        set.time_signature_manual,
        Some(AlsTimeSignature {
            numerator: 4,
            denominator: 4,
        })
    );

    // Group & Audio track fields
    assert_eq!(set.tracks.len(), 4);
    assert_eq!(set.tracks[0].kind, AlsTrackKind::Group);
    assert_eq!(set.tracks[0].pan_mode, AlsPanMode::SplitStereo);
    assert!(!set.tracks[0].speaker);
    assert!(set.tracks[0].solo);
    assert!(!set.tracks[0].unfolded);

    let kick = &set.tracks[1];
    assert_eq!(kick.track_group_id, Some(10));
    assert!(kick.frozen);
    assert!((kick.track_delay_ms - (-50.0)).abs() < 1e-9);
    assert_eq!(kick.monitoring_enum, AlsMonitoringMode::In);
    assert_eq!(kick.sends.len(), 1);
    assert!(kick.sends[0].pre_fader);
    assert_eq!(kick.take_lanes.len(), 1);
    assert!(!kick.take_lanes_folded);
    assert_eq!(kick.freeze_clips.len(), 1);
    assert_eq!(set.dropped_session_clips.len(), 1);
    assert_eq!(set.dropped_session_clips[0].kind, AlsClipKind::Audio);
    assert_eq!(set.dropped_session_clips[0].clip_name, "Session Kick");

    // Audio clip properties
    let ac = &kick.audio_clips[0];
    assert_eq!(ac.warp_mode, AlsWarpMode::ComplexPro);
    assert!((ac.complex_pro_params.formants - 85.0).abs() < 1e-9);
    assert_eq!(ac.warp_markers.len(), 2);
    assert!(ac.loop_region.loop_on);
    assert!((ac.loop_region.start_relative - 1.0).abs() < 1e-9);
    assert!((ac.fades.fade_in_len - 0.25).abs() < 1e-9);
    assert_eq!(ac.fades.crossfade_in_state, 1);
    assert!((ac.pitch_coarse - 3.0).abs() < 1e-9);
    assert!((ac.pitch_fine - (-12.5)).abs() < 1e-9);
    assert!((ac.sample_volume - 0.7).abs() < 1e-9);
    assert_eq!(ac.groove_id, Some(0));
    assert_eq!(ac.take_id, Some(2));
    assert_eq!(ac.clip_envelopes.len(), 1);

    // Forward pointees resolved!
    assert_eq!(
        set.pointee_table.get(&5001).map(|p| &p.kind),
        Some(&AlsPointeeKind::TrackMixer {
            param: AlsMixerParam::Speaker
        })
    );
    assert_eq!(
        set.pointee_table.get(&5002).map(|p| &p.kind),
        Some(&AlsPointeeKind::NativeDeviceParam {
            device_path: vec![AlsDevicePathSegment::Device(0)],
            device_tag: "AutoFilter2".to_string(),
            param_path: "Filter_Frequency".to_string(),
        })
    );
    assert_eq!(
        set.pointee_table.get(&5010).map(|p| &p.kind),
        Some(&AlsPointeeKind::ClipModulation {
            target: "TranspositionModulationTarget".to_string()
        })
    );
    assert_eq!(
        set.pointee_table.get(&6001).map(|p| &p.kind),
        Some(&AlsPointeeKind::ClipMidiController { controller: 1 })
    );

    // Bezier curve preserved
    match kick.automation_envelopes[1].events[0] {
        AlsAutomationEvent::Float(fe) => {
            let curve = fe.curve.expect("bezier curve");
            assert!((curve.c1_x - 0.25).abs() < 1e-9);
            assert!((curve.c1_y - 0.75).abs() < 1e-9);
        }
        other => panic!("expected FloatEvent, got {other:?}"),
    }

    // Native device params & sidechain
    match &kick.device_chain[0] {
        AlsDevice::Native {
            tag,
            params,
            sidechain,
            ..
        } => {
            assert_eq!(tag, "AutoFilter2");
            assert_eq!(
                params.get("Filter_Frequency"),
                Some(&AlsParamValue::Float(1200.5))
            );
            assert_eq!(params.get("FilterType"), Some(&AlsParamValue::Int(2)));
            let sc = sidechain.as_ref().expect("sidechain");
            assert!(sc.is_active_external());
            assert_eq!(sc.target, "AudioIn/Track.10/PostFxOut");
        }
        other => panic!("expected Native device, got {other:?}"),
    }

    // MIDI clip notes, MPE, program change, and clip envelope
    let mc = &set.tracks[2].midi_clips[0];
    assert_eq!(mc.bank_select_coarse, Some(2));
    assert_eq!(mc.bank_select_fine, Some(4));
    assert_eq!(mc.program_change, Some(17));
    assert_eq!(mc.notes.len(), 2);
    assert_eq!(mc.notes[0].key, 64);
    assert!((mc.notes[0].off_velocity - 32.0).abs() < 1e-9);
    assert!((mc.notes[0].velocity_deviation - (-10.0)).abs() < 1e-9);
    assert!((mc.notes[0].probability - 0.75).abs() < 1e-9);
    assert!(mc.notes[0].is_enabled);
    assert!(!mc.notes[1].is_enabled);
    assert_eq!(mc.per_note_events.len(), 1);
    assert_eq!(mc.per_note_events[0].cc, -2);
    assert_eq!(mc.per_note_events[0].note_id, 10);
    assert!((mc.per_note_events[0].events[0].value - 256.5).abs() < 1e-9);

    let report = summarize(&set);
    assert_eq!(report.unresolved_automation_envelopes, 0);
    assert_eq!(report.active_sidechains, 1);
    assert!(report.to_markdown().contains("Coverage Report"));
}

#[test]
fn parses_live_13_64_macros_nested_drum_rack_plugins_and_m4l() {
    let mut macros_xml = String::new();
    for i in 0..64 {
        macros_xml.push_str(&format!(
            r#"<MacroControls.{i}><Manual Value="{i}" /><AutomationTarget Id="{}" /></MacroControls.{i}>"#,
            2000 + i
        ));
    }
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="13.0_13013" Creator="Ableton Live 13.0b26">
  <LiveSet>
    <Tracks>
      <MidiTrack Id="1">
        <Name><EffectiveName Value="Kit &amp; FX" /></Name>
        <DeviceChain>
          <DeviceChain>
            <Devices>
              <DrumGroupDevice Id="0">
                <On><Manual Value="true" /></On>
                <UserName Value="My 808 Kit" />
                <NumVisibleMacroControls Value="16" />
                <MacroControls>{macros_xml}</MacroControls>
                <MacroDisplayNames.0 Value="Tone" />
                <MacroVariations>
                  <MacroSnapshots>
                    <MacroSnapshot Id="0">
                      <SnapshotName Value="Clean" />
                      <MacroValues.0 Value="64.5" />
                      <MacroValues.1 Value="12.0" />
                    </MacroSnapshot>
                  </MacroSnapshots>
                </MacroVariations>
                <ChainSelector><Manual Value="3" /></ChainSelector>
                <Branches>
                  <DrumBranch Id="0">
                    <Name><EffectiveName Value="Kick Pad" /></Name>
                    <BranchInfo>
                      <ReceivingNote Value="36" />
                      <SendingNote Value="60" />
                      <ChokeGroup Value="1" />
                    </BranchInfo>
                    <MixerDevice>
                      <Volume><Manual Value="0.9" /></Volume>
                      <Panorama><Manual Value="-0.2" /></Panorama>
                      <Speaker><Manual Value="true" /></Speaker>
                      <SendInfos>
                        <AudioBranchSendInfo Id="0">
                          <Send><Manual Value="0.4" /></Send>
                        </AudioBranchSendInfo>
                      </SendInfos>
                    </MixerDevice>
                    <DeviceChain>
                      <MidiToAudioDeviceChain>
                        <Devices>
                          <InstrumentGroupDevice Id="1">
                            <Branches>
                              <InstrumentBranch Id="0">
                                <Name><EffectiveName Value="Layer 1" /></Name>
                                <BranchSelectorRange><Min Value="0" /><Max Value="10" /><CrossfadeMin Value="0" /><CrossfadeMax Value="10" /></BranchSelectorRange>
                                <ZoneSettings>
                                  <KeyRange><Min Value="24" /><Max Value="72" /><CrossfadeMin Value="24" /><CrossfadeMax Value="72" /></KeyRange>
                                  <VelocityRange><Min Value="1" /><Max Value="127" /><CrossfadeMin Value="1" /><CrossfadeMax Value="127" /></VelocityRange>
                                </ZoneSettings>
                                <DeviceChain>
                                  <MidiToAudioDeviceChain>
                                    <Devices>
                                      <OriginalSimpler Id="2">
                                        <Filter_Freq>
                                          <Manual Value="880" />
                                          <MidiControllerRange><Min Value="20" /><Max Value="18000" /></MidiControllerRange>
                                          <KeyMidi><Channel Value="16" /><NoteOrController Value="0" /></KeyMidi>
                                        </Filter_Freq>
                                        <SampleRef><FileRef><Path Value="/samples/808.wav" /></FileRef></SampleRef>
                                      </OriginalSimpler>
                                    </Devices>
                                  </MidiToAudioDeviceChain>
                                </DeviceChain>
                              </InstrumentBranch>
                            </Branches>
                          </InstrumentGroupDevice>
                        </Devices>
                      </MidiToAudioDeviceChain>
                    </DeviceChain>
                  </DrumBranch>
                </Branches>
                <ReturnBranches>
                  <ReturnBranch Id="0">
                    <Name><EffectiveName Value="Pad Verb" /></Name>
                    <DeviceChain>
                      <AudioToAudioDeviceChain>
                        <Devices>
                          <Reverb Id="5"><On><Manual Value="true" /></On></Reverb>
                        </Devices>
                      </AudioToAudioDeviceChain>
                    </DeviceChain>
                  </ReturnBranch>
                </ReturnBranches>
              </DrumGroupDevice>
              <PluginDevice Id="10">
                <On><Manual Value="false" /></On>
                <PluginDesc>
                  <Vst3PluginInfo Id="0">
                    <Name Value="Pro-Q 4" />
                    <Manufacturer Value="FabFilter" />
                    <DeviceType Value="2" />
                    <Uid>
                      <Fields.0 Value="-313016974" />
                      <Fields.1 Value="1549813374" />
                      <Fields.2 Value="-1504849164" />
                      <Fields.3 Value="7703407" />
                    </Uid>
                    <Preset>
                      <Vst3Preset Id="0">
                        <ProcessorState>  0A 1B 2C 3D  </ProcessorState>
                        <ControllerState> FF00 </ControllerState>
                      </Vst3Preset>
                    </Preset>
                  </Vst3PluginInfo>
                </PluginDesc>
                <ParameterList>
                  <PluginFloatParameter Id="0">
                    <ParameterName Value="Gain" />
                    <ParameterId Value="42" />
                    <ParameterValue>
                      <Manual Value="0.5" />
                      <AutomationTarget Id="7001" />
                    </ParameterValue>
                  </PluginFloatParameter>
                </ParameterList>
              </PluginDevice>
              <AuPluginDevice Id="11">
                <On><Manual Value="true" /></On>
                <PluginDesc>
                  <AuPluginInfo Id="0">
                    <Name Value="Serum 2" />
                    <Manufacturer Value="Xfer Records" />
                    <ComponentType Value="1635085685" />
                    <ComponentSubType Value="1483109170" />
                    <ComponentManufacturer Value="1483105650" />
                    <Preset>
                      <AuPreset Id="0">
                        <Buffer>62706C6973743030</Buffer>
                      </AuPreset>
                    </Preset>
                  </AuPluginInfo>
                </PluginDesc>
              </AuPluginDevice>
              <VstPluginDevice Id="12">
                <PluginDesc>
                  <VstPluginInfo Id="0">
                    <PlugName Value="Legacy Synth" />
                    <UniqueId Value="12345" />
                    <Preset><VstPreset Id="0"><Buffer>DEADBEEF</Buffer></VstPreset></Preset>
                  </VstPluginInfo>
                </PluginDesc>
              </VstPluginDevice>
              <MxDeviceAudioEffect Id="13">
                <On><Manual Value="true" /></On>
                <UserName Value="Color Limiter" />
                <PatchRef><FileRef><Path Value="/m4l/Color Limiter.amxd" /></FileRef></PatchRef>
                <MxDFloatParameter Id="0">
                  <Name Value="Saturation" />
                  <Timeable><AutomationTarget Id="8001" /></Timeable>
                </MxDFloatParameter>
              </MxDeviceAudioEffect>
            </Devices>
          </DeviceChain>
        </DeviceChain>
      </MidiTrack>
    </Tracks>
    <MainTrack />
  </LiveSet>
</Ableton>"#
    );

    // Also test gzip streaming round-trip via parse_bytes!
    let gz = als::gzip::encode(xml.as_bytes()).expect("gzip encode");
    let set = parse_bytes(&gz).expect("parse gzipped live 13 set");
    assert_eq!(set.live_major, Some(13));
    assert_eq!(set.tracks[0].name, "Kit & FX");
    let devs = &set.tracks[0].device_chain;
    assert_eq!(devs.len(), 5);

    // Drum rack + 64 macros + variations + nested rack + macro mapping
    match &devs[0] {
        AlsDevice::Rack {
            kind,
            macros,
            variations,
            chains,
            return_chains,
            chain_selector,
            visible_macros,
            ..
        } => {
            assert_eq!(*kind, AlsRackKind::Drum);
            assert_eq!(macros.len(), 64);
            assert_eq!(macros[0].name, "Tone");
            assert!((macros[63].value - 63.0).abs() < 1e-9);
            assert_eq!(*visible_macros, 16);
            assert!((chain_selector - 3.0).abs() < 1e-9);
            assert_eq!(variations.len(), 1);
            assert_eq!(variations[0].name, "Clean");
            assert_eq!(chains.len(), 1);
            assert_eq!(
                chains[0]
                    .drum_pad
                    .map(|p| (p.receiving_note, p.sending_note, p.choke_group)),
                Some((36, 60, 1))
            );
            assert_eq!(chains[0].mixer.sends.len(), 1);
            assert!((chains[0].mixer.sends[0] - 0.4).abs() < 1e-9);
            assert_eq!(return_chains.len(), 1);
            assert_eq!(return_chains[0].devices.len(), 1);

            // Inner Instrument Rack captures the KeyMidi macro mapping on OriginalSimpler
            match &chains[0].devices[0] {
                AlsDevice::Rack {
                    kind: inner_kind,
                    chains: inner_chains,
                    macro_mappings,
                    ..
                } => {
                    assert_eq!(*inner_kind, AlsRackKind::Instrument);
                    assert_eq!(
                        inner_chains[0].key_range.map(|r| (r.min, r.max)),
                        Some((24, 72))
                    );
                    assert_eq!(macro_mappings.len(), 1);
                    assert_eq!(macro_mappings[0].macro_index, 0);
                    assert_eq!(macro_mappings[0].target_param, "Filter_Freq");
                    assert!((macro_mappings[0].max - 18000.0).abs() < 1e-9);
                }
                other => panic!("expected inner rack, got {other:?}"),
            }
        }
        other => panic!("expected Drum rack, got {other:?}"),
    }

    // VST3, AU, VST2, M4L
    match &devs[1] {
        AlsDevice::Vst3Plugin {
            name,
            vendor,
            uid_fields,
            proc_state_hex,
            ctrl_state_hex,
            bypassed,
            params,
            ..
        } => {
            assert_eq!(name, "Pro-Q 4");
            assert_eq!(vendor.as_deref(), Some("FabFilter"));
            assert_eq!(*uid_fields, [-313016974, 1549813374, -1504849164, 7703407]);
            assert_eq!(proc_state_hex.as_deref(), Some("0A1B2C3D"));
            assert_eq!(ctrl_state_hex.as_deref(), Some("FF00"));
            assert!(*bypassed);
            assert_eq!(params.len(), 1);
            assert_eq!(params[0].parameter_id, 42);
        }
        other => panic!("expected Vst3Plugin, got {other:?}"),
    }

    match &devs[2] {
        AlsDevice::AuPlugin {
            name,
            vendor,
            comp_type,
            comp_subtype,
            comp_manu,
            buffer_hex,
            ..
        } => {
            assert_eq!(name, "Serum 2");
            assert_eq!(vendor.as_deref(), Some("Xfer Records"));
            assert_eq!(*comp_type, 1635085685);
            assert_eq!(*comp_subtype, 1483109170);
            assert_eq!(*comp_manu, 1483105650);
            assert_eq!(buffer_hex.as_deref(), Some("62706C6973743030"));
        }
        other => panic!("expected AuPlugin, got {other:?}"),
    }

    match &devs[3] {
        AlsDevice::Vst2Plugin {
            name,
            unique_id,
            buffer_hex,
            ..
        } => {
            assert_eq!(name, "Legacy Synth");
            assert_eq!(*unique_id, Some(12345));
            assert_eq!(buffer_hex.as_deref(), Some("DEADBEEF"));
        }
        other => panic!("expected Vst2Plugin, got {other:?}"),
    }

    match &devs[4] {
        AlsDevice::Unknown {
            tag,
            user_name,
            sample_refs,
            raw_xml,
            ..
        } => {
            assert_eq!(tag, "MxDeviceAudioEffect");
            assert_eq!(user_name, "Color Limiter");
            assert_eq!(sample_refs.len(), 1);
            assert_eq!(
                sample_refs[0].path.as_deref(),
                Some("/m4l/Color Limiter.amxd")
            );
            assert!(!raw_xml.is_empty());
        }
        other => panic!("expected Unknown M4L, got {other:?}"),
    }

    // Plugin & M4L pointees recorded cleanly
    assert_eq!(
        set.pointee_table.get(&7001).map(|p| &p.kind),
        Some(&AlsPointeeKind::PluginParam {
            device_path: vec![AlsDevicePathSegment::Device(1)],
            plugin_name: "Pro-Q 4".to_string(),
            parameter_id: 42,
            parameter_name: "Gain".to_string(),
        })
    );
    assert_eq!(
        set.pointee_table.get(&8001).map(|p| &p.kind),
        Some(&AlsPointeeKind::M4lParam {
            device_path: vec![AlsDevicePathSegment::Device(4)],
            device_tag: "MxDeviceAudioEffect".to_string(),
            param_name: "Saturation".to_string(),
        })
    );
}

#[cfg(feature = "gzip")]
#[test]
fn parses_dit_contract_als_fixtures_via_parse_file() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dit-daw-ableton/fixtures/Contract Fixtures Project");
    let arranged = als::parse_file(&dir.join("Arranged Set.als")).expect("Arranged Set.als");
    assert!((arranged.tempo_manual - 126.0).abs() < 1e-9);
    assert_eq!(arranged.tracks.len(), 4);
    assert_eq!(arranged.dropped_session_clips.len(), 3);

    let volatile = als::parse_file(&dir.join("Volatile Set.als")).expect("Volatile Set.als");
    assert!((volatile.tempo_manual - 92.0).abs() < 1e-9);
    assert_eq!(volatile.tracks.len(), 1);
    assert_eq!(volatile.tracks[0].audio_clips.len(), 1);
    assert_eq!(volatile.tracks[0].audio_clips[0].warp_markers.len(), 2);

    let empty = als::parse_file(&dir.join("Empty Set.als")).expect("Empty Set.als");
    assert!((empty.tempo_manual - 120.0).abs() < 1e-9);
}
