//! Env-gated real-set integration tests (`TRACE_ALS_SET_A`, `TRACE_ALS_SET_B`).
//!
//! Skipped silently when the environment variables are unset so CI and clean checkouts pass
//! without external local Ableton projects.

#[cfg(feature = "gzip")]
mod real_sets {
    use std::path::Path;
    use std::time::Instant;

    use als::{parse_file, summarize};

    #[test]
    fn real_set_a_matches_census_counts() {
        let Ok(path) = std::env::var("TRACE_ALS_SET_A") else {
            return;
        };
        let set = parse_file(Path::new(&path)).expect("parse Set A");
        let r = summarize(&set);

        assert_eq!(set.tracks.len(), 61);
        assert_eq!(r.arrangement_audio_clips, 1509);
        assert_eq!(r.arrangement_midi_clips, 130);
        assert_eq!(r.total_midi_notes, 8554);
        assert_eq!(r.muted_midi_notes, 1766);
        assert_eq!(r.take_lanes, 43);
        assert_eq!(r.freeze_clips, 64);
        assert_eq!(r.active_sidechains, 4);
        assert_eq!(r.active_automation_envelopes, 27);
        assert_eq!(r.unresolved_automation_envelopes, 0);
        assert_eq!(r.midi_clip_envelopes, 24);
        assert_eq!(r.audio_effect_racks, 25);
        assert_eq!(r.vst3_plugins, 44);
        assert_eq!(r.au_plugins, 43);
    }

    #[test]
    fn real_set_b_matches_census_counts_and_performance_gate() {
        let Ok(path) = std::env::var("TRACE_ALS_SET_B") else {
            return;
        };
        let start = Instant::now();
        let set = parse_file(Path::new(&path)).expect("parse Set B");
        let elapsed = start.elapsed();
        let r = summarize(&set);

        assert!(
            elapsed.as_secs_f64() < 5.0,
            "Set B parse exceeded 5.0s gate: {elapsed:?}"
        );
        assert_eq!(set.tracks.len(), 95);
        assert_eq!(r.arrangement_audio_clips, 1706);
        assert_eq!(r.looped_audio_clips, 14);
        assert_eq!(r.warp_mode_counts.get("Texture").copied(), Some(581));
        assert_eq!(r.warp_mode_counts.get("Complex Pro").copied(), Some(137));
        assert_eq!(r.arrangement_midi_clips, 434);
        assert_eq!(r.total_midi_notes, 8638);
        assert_eq!(r.grooved_audio_clips, 1185);
        assert_eq!(r.drum_racks, 3);
        assert_eq!(r.rack_return_chains, 5);
        assert_eq!(r.device_histogram.get("OriginalSimpler").copied(), Some(32));
        // 217 real SampleRef/FileRef entries (excluding stale SourceContext/LastPresetRef refs).
        assert_eq!(r.simpler_sample_refs, 217);
        assert_eq!(r.device_histogram.get("DrumCell").copied(), Some(16));
        assert_eq!(r.active_sidechains, 9);
        assert_eq!(r.active_automation_envelopes, 33);
        assert_eq!(r.unresolved_automation_envelopes, 0);
        assert_eq!(r.vst3_plugins, 81);
        assert_eq!(r.au_plugins, 60);
    }
}
