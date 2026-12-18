use dit_core::{
    DeepAutomationDiff, DeepChangeStatus, DeepClipKind, DeepMidiSummary, DeepRoutingDiff,
    DeepSendDiff, DeepValueChange, MAX_DEEP_PARAMS_PER_DEVICE, PartDiffContext,
};

use super::{describe, diff_part, extract_locators};

#[test]
fn reports_mixer_volume_pan_mute_and_named_send_changes() {
    let before = br#"<AudioTrack Id="1"><DeviceChain><Mixer>
        <Speaker><Manual Value="true" /></Speaker>
        <Volume><Manual Value="1.0" /></Volume>
        <Pan><Manual Value="0.0" /></Pan>
        <Sends><TrackSendHolder Id="0"><Send><Manual Value="0.0" /></Send></TrackSendHolder></Sends>
    </Mixer></DeviceChain></AudioTrack>"#;
    let after = br#"<AudioTrack Id="1"><DeviceChain><Mixer>
        <Speaker><Manual Value="false" /></Speaker>
        <Volume><Manual Value="0.501187" /></Volume>
        <Pan><Manual Value="0.5" /></Pan>
        <Sends><TrackSendHolder Id="0"><Send><Manual Value="0.4" /></Send></TrackSendHolder></Sends>
    </Mixer></DeviceChain></AudioTrack>"#;

    let ctx = PartDiffContext {
        return_names: vec!["A Reverb".to_string()],
        locators: vec![],
        beats_per_bar: None,
    };
    let part = describe(Some("AudioTrack"), before, after, &ctx);
    assert_eq!(
        part.details,
        vec![
            "muted",
            "volume 0.0 dB -> -6.0 dB",
            "pan C -> 25R",
            "increased send to A Reverb",
        ]
    );
    assert!(part.blob_only_plugins.is_empty());

    let structured = diff_part(Some("AudioTrack"), before, after, &ctx);
    let mixer = structured.mixer.expect("mixer diff");
    assert_eq!(
        mixer.muted,
        Some(DeepValueChange {
            from: Some(false),
            to: Some(true),
        })
    );
    assert_eq!(
        mixer.volume_db,
        Some(DeepValueChange {
            from: Some(0.0),
            to: Some(-6.0),
        })
    );
    assert_eq!(
        mixer.pan,
        Some(DeepValueChange {
            from: Some(0.0),
            to: Some(0.5),
        })
    );
    assert_eq!(
        mixer.pan_display,
        Some(DeepValueChange {
            from: Some("C".to_string()),
            to: Some("25R".to_string()),
        })
    );
    assert_eq!(
        mixer.sends,
        vec![DeepSendDiff {
            target: "A Reverb".to_string(),
            from_db: None,
            to_db: Some(-8.0),
        }]
    );
}

#[test]
fn reports_stock_device_bypass_and_parameter_values() {
    let before = br#"<AudioTrack Id="1"><DeviceChain><Devices>
        <GlueCompressor Id="1">
            <On><Manual Value="true" /></On>
            <Threshold><Manual Value="-10" /></Threshold>
            <Makeup><Manual Value="0" /></Makeup>
        </GlueCompressor>
        <Eq8 Id="2">
            <On><Manual Value="true" /></On>
            <Bands.0><Freq><Manual Value="100" /></Freq></Bands.0>
        </Eq8>
    </Devices></DeviceChain></AudioTrack>"#;
    let after = br#"<AudioTrack Id="1"><DeviceChain><Devices>
        <GlueCompressor Id="1">
            <On><Manual Value="true" /></On>
            <Threshold><Manual Value="-18" /></Threshold>
            <Makeup><Manual Value="3.5" /></Makeup>
        </GlueCompressor>
        <Eq8 Id="2">
            <On><Manual Value="false" /></On>
            <Bands.0><Freq><Manual Value="100" /></Freq></Bands.0>
        </Eq8>
    </Devices></DeviceChain></AudioTrack>"#;

    let part = describe(
        Some("AudioTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert_eq!(
        part.details,
        vec![
            "tweaked Glue Compressor (Makeup: 0 -> 3.5, Threshold: -10 -> -18)",
            "bypassed EQ Eight",
        ]
    );
    assert!(part.blob_only_plugins.is_empty());

    let structured = diff_part(
        Some("AudioTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert_eq!(structured.devices.len(), 2);
    assert_eq!(structured.devices[0].name, "Glue Compressor");
    assert_eq!(structured.devices[0].tag, "GlueCompressor");
    assert!(!structured.devices[0].is_plugin);
    assert_eq!(structured.devices[0].params.len(), 2);
    assert_eq!(structured.devices[1].name, "EQ Eight");
    assert_eq!(
        structured.devices[1].bypassed,
        Some(DeepValueChange {
            from: Some(false),
            to: Some(true),
        })
    );
}

#[test]
fn reports_third_party_plugin_blob_change_by_plugin_name() {
    let before = br#"<MidiTrack Id="2"><DeviceChain><Devices>
        <PluginDevice Id="1"><PluginDesc><Vst3PluginInfo Id="0"><Name Value="Serum 2" />
            <Preset><Vst3Preset Id=""><ProcessorState>blob:aaa</ProcessorState></Vst3Preset></Preset>
        </Vst3PluginInfo></PluginDesc></PluginDevice>
        <PluginDevice Id="2"><PluginDesc><Vst3PluginInfo Id="0"><Name Value="Kontakt 8" />
            <Preset><Vst3Preset Id=""><ProcessorState>blob:bbb</ProcessorState></Vst3Preset></Preset>
        </Vst3PluginInfo></PluginDesc></PluginDevice>
    </Devices></DeviceChain></MidiTrack>"#;
    let after = br#"<MidiTrack Id="2"><DeviceChain><Devices>
        <PluginDevice Id="1"><PluginDesc><Vst3PluginInfo Id="0"><Name Value="Serum 2" />
            <Preset><Vst3Preset Id=""><ProcessorState>blob:ccc</ProcessorState></Vst3Preset></Preset>
        </Vst3PluginInfo></PluginDesc></PluginDevice>
        <PluginDevice Id="2"><PluginDesc><Vst3PluginInfo Id="0"><Name Value="Kontakt 8" />
            <Preset><Vst3Preset Id=""><ProcessorState>blob:bbb</ProcessorState></Vst3Preset></Preset>
        </Vst3PluginInfo></PluginDesc></PluginDevice>
    </Devices></DeviceChain></MidiTrack>"#;

    let part = describe(
        Some("MidiTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert!(part.details.is_empty());
    assert_eq!(part.blob_only_plugins, vec!["Serum 2"]);

    let structured = diff_part(
        Some("MidiTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert_eq!(structured.devices.len(), 1);
    assert_eq!(structured.devices[0].name, "Serum 2");
    assert!(structured.devices[0].is_plugin);
    assert!(structured.devices[0].blob_changed);
    assert!(!structured.devices[0].rack_changed);
}

#[test]
fn reports_midi_chord_shape_locators_and_resolved_automation_targets() {
    let before = br#"<MidiTrack Id="3">
        <AutomationEnvelopes><Envelopes><AutomationEnvelope Id="0">
            <EnvelopeTarget><PointeeId Value="42" /></EnvelopeTarget>
            <Automation><Events><FloatEvent Id="0" Time="0" Value="0.5" /></Events></Automation>
        </AutomationEnvelope></Envelopes></AutomationEnvelopes>
        <DeviceChain>
            <Mixer><Volume><AutomationTarget Id="42" /><Manual Value="1.0" /></Volume></Mixer>
            <MainSequencer><ClipSlotList><ClipSlot Id="0"><Value>
                <MidiClip Id="1"><Name Value="Chorus Chords" /><CurrentStart Value="64" /><CurrentEnd Value="80" />
                    <Notes><KeyTracks>
                        <KeyTrack Id="0"><Notes><MidiNoteEvent Time="0" Duration="1" Velocity="100" /></Notes><MidiKey Value="60" /></KeyTrack>
                    </KeyTracks></Notes>
                </MidiClip>
            </Value></ClipSlot></ClipSlotList></MainSequencer>
        </DeviceChain>
    </MidiTrack>"#;
    let after = br#"<MidiTrack Id="3">
        <AutomationEnvelopes><Envelopes><AutomationEnvelope Id="0">
            <EnvelopeTarget><PointeeId Value="42" /></EnvelopeTarget>
            <Automation><Events><FloatEvent Id="0" Time="0" Value="0.8" /></Events></Automation>
        </AutomationEnvelope></Envelopes></AutomationEnvelopes>
        <DeviceChain>
            <Mixer><Volume><AutomationTarget Id="42" /><Manual Value="1.0" /></Volume></Mixer>
            <MainSequencer><ClipSlotList><ClipSlot Id="0"><Value>
                <MidiClip Id="1"><Name Value="Chorus Chords" /><CurrentStart Value="64" /><CurrentEnd Value="80" />
                    <Notes><KeyTracks>
                        <KeyTrack Id="0"><Notes><MidiNoteEvent Time="0" Duration="2" Velocity="100" /></Notes><MidiKey Value="60" /></KeyTrack>
                        <KeyTrack Id="1"><Notes><MidiNoteEvent Time="0" Duration="2" Velocity="100" /></Notes><MidiKey Value="64" /></KeyTrack>
                        <KeyTrack Id="2"><Notes><MidiNoteEvent Time="0" Duration="2" Velocity="100" /></Notes><MidiKey Value="67" /></KeyTrack>
                    </KeyTracks></Notes>
                </MidiClip>
            </Value></ClipSlot></ClipSlotList></MainSequencer>
        </DeviceChain>
    </MidiTrack>"#;

    let ctx = PartDiffContext {
        return_names: vec![],
        locators: vec![(0.0, "Intro".to_string()), (64.0, "Chorus".to_string())],
        beats_per_bar: Some(4.0),
    };
    let part = describe(Some("MidiTrack"), before, after, &ctx);
    assert_eq!(
        part.details,
        vec![
            "edited MIDI notes in \"Chorus Chords\" (+2 notes, polyphonic chords, C3-G3, in Chorus)",
            "automated Volume",
        ]
    );
    assert!(part.blob_only_plugins.is_empty());

    let structured = diff_part(Some("MidiTrack"), before, after, &ctx);
    assert_eq!(structured.clips.len(), 1);
    let clip = &structured.clips[0];
    assert_eq!(clip.kind, DeepClipKind::Midi);
    assert_eq!(clip.name, "Chorus Chords");
    assert_eq!(clip.status, DeepChangeStatus::Changed);
    assert_eq!(clip.bar_range, Some([17.0, 21.0]));
    assert_eq!(clip.locator.as_deref(), Some("Chorus"));
    assert!(clip.content_changed);
    assert_eq!(
        clip.midi_summary,
        Some(DeepMidiSummary {
            note_count_before: 1,
            note_count_after: 3,
            min_key: Some(60),
            max_key: Some(67),
            min_key_name: Some("C3".to_string()),
            max_key_name: Some("G3".to_string()),
            max_polyphony: 3,
        })
    );
    assert_eq!(
        structured.automation,
        vec![DeepAutomationDiff {
            target: "Volume".to_string(),
            status: DeepChangeStatus::Changed,
        }]
    );
}

#[test]
fn extracts_arrangement_locators_sorted_by_beat() {
    let gap = br#"<LiveSet><Locators><Locators>
        <Locator Id="1"><Time Value="64" /><Name Value="Chorus" /></Locator>
        <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
    </Locators></Locators></LiveSet>"#;
    assert_eq!(
        extract_locators(gap),
        vec![(0.0, "Intro".to_string()), (64.0, "Chorus".to_string())]
    );
}

#[test]
fn reports_master_device_additions_and_removals() {
    let before = br#"<MainTrack><DeviceChain><Devices>
        <Eq8 Id="1"><On><Manual Value="true" /></On></Eq8>
    </Devices></DeviceChain></MainTrack>"#;
    let after = br#"<MainTrack><DeviceChain><Devices>
        <Limiter Id="2"><On><Manual Value="true" /></On></Limiter>
    </Devices></DeviceChain></MainTrack>"#;

    let part = describe(
        Some("MainTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert_eq!(part.details, vec!["+Limiter", "\u{2212}EQ Eight"]);
    assert!(part.blob_only_plugins.is_empty());

    let structured = diff_part(
        Some("MainTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert_eq!(structured.devices.len(), 2);
    assert_eq!(structured.devices[0].name, "Limiter");
    assert_eq!(structured.devices[0].status, DeepChangeStatus::Added);
    assert_eq!(structured.devices[1].name, "EQ Eight");
    assert_eq!(structured.devices[1].status, DeepChangeStatus::Removed);
}

#[test]
fn caps_device_params_with_more_params_count_and_preserves_total_in_prompt_text() {
    let mut before = String::from(
        r#"<AudioTrack Id="1"><Freeze Value="false" /><AudioInputRouting><Target Value="Ext. In" /></AudioInputRouting><DeviceChain><Devices><Eq8 Id="1">"#,
    );
    let mut after = String::from(
        r#"<AudioTrack Id="1"><Freeze Value="true" /><AudioInputRouting><Target Value="Resampling" /></AudioInputRouting><DeviceChain><Devices><Eq8 Id="1">"#,
    );
    let total = MAX_DEEP_PARAMS_PER_DEVICE + 3;
    for i in 0..total {
        before.push_str(&format!(
            r#"<Param{i:02}><Manual Value="0" /></Param{i:02}>"#
        ));
        after.push_str(&format!(
            r#"<Param{i:02}><Manual Value="1" /></Param{i:02}>"#
        ));
    }
    before.push_str("</Eq8></Devices></DeviceChain></AudioTrack>");
    after.push_str("</Eq8></Devices></DeviceChain></AudioTrack>");

    let structured = diff_part(
        Some("AudioTrack"),
        before.as_bytes(),
        after.as_bytes(),
        &PartDiffContext::default(),
    );
    assert_eq!(
        structured.frozen,
        Some(DeepValueChange {
            from: Some(false),
            to: Some(true),
        })
    );
    assert_eq!(
        structured.routing,
        Some(DeepRoutingDiff {
            input: Some(DeepValueChange {
                from: Some("Ext. In".into()),
                to: Some("Resampling".into()),
            }),
            output: None,
        })
    );
    assert_eq!(structured.devices.len(), 1);
    assert_eq!(
        structured.devices[0].params.len(),
        MAX_DEEP_PARAMS_PER_DEVICE
    );
    assert_eq!(structured.devices[0].more_params_count, Some(3));

    let part = describe(
        Some("AudioTrack"),
        before.as_bytes(),
        after.as_bytes(),
        &PartDiffContext::default(),
    );
    assert_eq!(
        part.details,
        vec![
            "froze track",
            "changed routing",
            &format!("tweaked EQ Eight ({total} params)"),
        ]
    );
    assert!(part.blob_only_plugins.is_empty());
}

#[test]
fn extracts_vst2_plug_name_and_skips_source_context_for_audio_clip_sample_name() {
    let before = br#"<AudioTrack Id="1"><DeviceChain><Devices /></DeviceChain><MainSequencer><Sample><ArrangerAutomation><Events /></ArrangerAutomation></Sample></MainSequencer></AudioTrack>"#;
    let after = br#"<AudioTrack Id="1">
        <DeviceChain><Devices>
            <PluginDevice Id="10">
                <PluginDesc>
                    <VstPluginInfo>
                        <PlugName Value="Serum" />
                    </VstPluginInfo>
                </PluginDesc>
            </PluginDevice>
        </Devices></DeviceChain>
        <MainSequencer><Sample><ArrangerAutomation><Events>
            <AudioClip Id="20">
                <Name Value="Kick" />
                <CurrentStart Value="0" />
                <CurrentEnd Value="4" />
                <SampleRef>
                    <SourceContext>
                        <SourceContext>
                            <OriginalFileRef>
                                <FileRef>
                                    <RelativePath Value="Samples/Stale/old-browser.wav" />
                                </FileRef>
                            </OriginalFileRef>
                        </SourceContext>
                    </SourceContext>
                    <FileRef>
                        <RelativePath Value="Samples/Imported/real-kick.wav" />
                    </FileRef>
                </SampleRef>
            </AudioClip>
        </Events></ArrangerAutomation></Sample></MainSequencer>
    </AudioTrack>"#;

    let structured = diff_part(
        Some("AudioTrack"),
        before,
        after,
        &PartDiffContext::default(),
    );
    assert_eq!(structured.devices.len(), 1);
    assert_eq!(structured.devices[0].name, "Serum");
    assert_eq!(structured.clips.len(), 1);
    assert_eq!(
        structured.clips[0].sample_name.as_deref(),
        Some("real-kick.wav")
    );
}

#[test]
fn formats_ableton_midi_note_names_and_pan_display_across_full_range() {
    use super::format::{format_pan, midi_note_name};

    assert_eq!(midi_note_name(0), "C-2");
    assert_eq!(midi_note_name(11), "B-2");
    assert_eq!(midi_note_name(12), "C-1");
    assert_eq!(midi_note_name(24), "C0");
    assert_eq!(midi_note_name(36), "C1");
    assert_eq!(midi_note_name(48), "C2");
    assert_eq!(midi_note_name(60), "C3");
    assert_eq!(midi_note_name(61), "C#3");
    assert_eq!(midi_note_name(69), "A3");
    assert_eq!(midi_note_name(79), "G4");
    assert_eq!(midi_note_name(127), "G8");

    assert_eq!(format_pan(0.0), "C");
    assert_eq!(format_pan(-0.009), "C");
    assert_eq!(format_pan(-0.48), "24L");
    assert_eq!(format_pan(-1.0), "50L");
    assert_eq!(format_pan(-1.4), "50L");
    assert_eq!(format_pan(0.5), "25R");
    assert_eq!(format_pan(1.0), "50R");
    assert_eq!(format_pan(1.4), "50R");
}
