//! The Ableton Live module of dit: reads a Live set into dit-core's objects.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use dit_core::{
    Arrangement, Backup, Daw, DawError, DeepPartDiff, LogState, MergeOutcome, PartDiff,
    PartDiffContext, SampleRef, ScriptKit, SetMeta, StructureTrack, TitleHint, TrackKind,
    TrackPick, Tree,
};

mod backups;
mod blob_norm;
mod diff_detail;
mod gzip;
mod mask;
mod merge;
mod openset;
mod parse;
mod project;
mod script;
mod split;
mod xml_scan;

pub struct Ableton;

impl Daw for Ableton {
    fn id(&self) -> &'static str {
        "ableton"
    }

    fn display_name(&self) -> &'static str {
        "Ableton Live"
    }

    fn version_label(&self) -> &'static str {
        "Live"
    }

    fn infer_track_kind(&self, tag: Option<&str>) -> TrackKind {
        match tag {
            Some("AudioTrack") => TrackKind::Audio,
            Some("MidiTrack") => TrackKind::Midi,
            Some("ReturnTrack") => TrackKind::Return,
            Some("GroupTrack") => TrackKind::Group,
            Some("MasterTrack" | "MainTrack") => TrackKind::Master,
            _ => TrackKind::Other,
        }
    }

    fn section_display_name(&self, tag: &str) -> Option<&'static str> {
        match tag {
            "MasterTrack" => Some("Master track"),
            "MainTrack" => Some("Main track"),
            "PreHearTrack" => Some("Cue / Pre-hear"),
            "Scenes" => Some("Scenes"),
            "Locators" => Some("Locators"),
            "Transport" => Some("Transport"),
            _ => None,
        }
    }

    fn is_track_renumber(
        &self,
        earlier: &StructureTrack,
        earlier_pos: usize,
        current: &StructureTrack,
        current_pos: usize,
    ) -> bool {
        enum Key<'a> {
            Literal,
            Numbered(&'a str),
            ReturnLettered(&'a str),
        }
        fn key(track: &StructureTrack, pos: usize) -> Key<'_> {
            let name = track.name.as_str();
            match track.kind {
                TrackKind::Return => {
                    if (1..=26).contains(&pos) {
                        let letter = (b'A' + (pos - 1) as u8) as char;
                        if let Some(rest) = name.strip_prefix(letter)
                            && (rest.is_empty() || rest.starts_with([' ', '-']))
                        {
                            return Key::ReturnLettered(rest);
                        }
                    }
                    Key::Literal
                }
                TrackKind::Master => Key::Literal,
                _ => {
                    let digits_end = name.bytes().take_while(|b| b.is_ascii_digit()).count();
                    if digits_end > 0 && name[..digits_end].parse::<usize>().ok() == Some(pos) {
                        Key::Numbered(&name[digits_end..])
                    } else {
                        Key::Literal
                    }
                }
            }
        }
        earlier.name != current.name
            && earlier_pos != current_pos
            && match (key(earlier, earlier_pos), key(current, current_pos)) {
                (Key::Numbered(a), Key::Numbered(b)) => a == b,
                (Key::ReturnLettered(a), Key::ReturnLettered(b)) => a == b,
                _ => false,
            }
    }

    fn strip_track_prefix<'a>(&self, name: &'a str) -> &'a str {
        let digits = name.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 {
            let rest = name[digits..].trim_start_matches(['-', ' ', '_']);
            if !rest.is_empty() {
                return rest;
            }
        }
        let bytes = name.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_lowercase()
            && matches!(bytes[1], b'-' | b' ')
            && bytes[2].is_ascii_alphabetic()
        {
            return name[2..].trim_start();
        }
        name
    }

    fn llm_prompt_hint(&self) -> Option<&'static str> {
        Some(
            "DAW context (Ableton Live): strip leading track numbers (e.g. 61 DRUMS -> drums, 8-SYNTHS -> synths) and return letters (A Reverb) when deriving scopes; ignore generic names like 8-GROUP, 1-Audio, 2 MIDI.",
        )
    }

    fn set_extensions(&self) -> &'static [&'static str] {
        &["als"]
    }

    fn managed_subfolders(&self) -> &'static [&'static str] {
        &[
            "Samples",
            "Backup",
            "Freeze",
            "Recorded",
            "Ableton Project Info",
        ]
    }

    fn is_project_folder(&self, dir: &Path) -> bool {
        project::is_project_folder(dir)
    }

    fn prepare_project_folder(&self, dir: &Path) -> io::Result<()> {
        project::prepare_project_folder(dir)
    }

    fn find_sets(&self, project: &Path) -> io::Result<Vec<PathBuf>> {
        project::find_sets(project)
    }

    fn decode(&self, file: &[u8]) -> Result<Vec<u8>, DawError> {
        gzip::decode(file)
    }

    fn encode(&self, doc: &[u8]) -> Result<Vec<u8>, DawError> {
        gzip::encode(doc)
    }

    fn split(&self, doc: &[u8]) -> Result<Tree, DawError> {
        split::split(doc)
    }

    fn mask(&self, text: &[u8], side: &mut Vec<String>) -> Vec<u8> {
        mask::mask(text, side)
    }

    fn unmask(&self, text: &[u8], side: &[String]) -> Result<(Vec<u8>, usize), DawError> {
        mask::unmask(text, side)
    }

    fn parse(&self, doc: &[u8]) -> Result<SetMeta, DawError> {
        parse::parse(doc)
    }

    fn arrangement(&self, doc: &[u8]) -> Result<Arrangement, DawError> {
        parse::arrangement(doc)
    }

    fn sample_refs(&self, doc: &[u8]) -> Result<Vec<SampleRef>, DawError> {
        parse::sample_refs(doc)
    }

    fn list_backups(&self, set: &Path) -> io::Result<Vec<Backup>> {
        backups::list_backups(set)
    }

    fn app_names(&self) -> &'static [&'static str] {
        &["Live", "Ableton Live"]
    }

    /// Live's own bundle identifier, as `mdls -name kMDItemCFBundleIdentifier` reads it from an installed Live 12.
    fn bundle_ids(&self) -> &'static [&'static str] {
        &["com.ableton.live"]
    }

    fn track_colour(&self, index: i64) -> Option<&'static str> {
        parse::palette::palette_color(index)
    }

    fn device_display_name(&self, class_name: &str, name: &str) -> Option<String> {
        Some(parse::device_display_name(class_name, name))
    }

    fn log_open_set(&self, home: &Path) -> io::Result<LogState> {
        openset::log_open_set(home)
    }

    fn title_hint(&self, owner: &str, title: &str) -> Option<TitleHint> {
        openset::owner_matches(owner)
            .then(|| openset::title_stem(title))
            .flatten()
            .map(|set_stem| TitleHint { set_stem })
    }

    fn project_roots(&self, home: &Path) -> io::Result<Vec<PathBuf>> {
        openset::project_roots(home)
    }

    fn script_kit(&self, home: &Path) -> Option<ScriptKit> {
        Some(script::kit(home))
    }

    fn script_enabled(&self, home: &Path) -> io::Result<Option<bool>> {
        openset::script_enabled(home)
    }

    fn diff_part(
        &self,
        tag: Option<&str>,
        before: &[u8],
        after: &[u8],
        context: &PartDiffContext,
    ) -> DeepPartDiff {
        diff_detail::diff_part(tag, before, after, context)
    }

    fn describe_part_diff(
        &self,
        tag: Option<&str>,
        before: &[u8],
        after: &[u8],
        context: &PartDiffContext,
    ) -> PartDiff {
        diff_detail::describe(tag, before, after, context)
    }

    fn blob_diff_digest(&self, tag: Option<&str>, bytes: &[u8]) -> [u8; 32] {
        blob_norm::blob_diff_digest(tag, bytes)
    }

    fn extract_locators(&self, gap_text: &[u8]) -> Vec<(f64, String)> {
        diff_detail::extract_locators(gap_text)
    }

    fn merge_documents(
        &self,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
        picks: &BTreeMap<String, TrackPick>,
    ) -> Result<MergeOutcome, DawError> {
        merge::merge_documents(base, ours, theirs, picks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_itself_as_ableton_with_the_als_extension() {
        assert_eq!(Ableton.id(), "ableton");
        assert_eq!(Ableton.set_extensions(), &["als"]);
        assert_eq!(Ableton.managed_subfolders().len(), 5);
    }

    #[test]
    fn colours_a_live_track_index_from_the_palette_saved_sets_use() {
        assert_eq!(Ableton.track_colour(12), Some("#e553a0"));
        assert_eq!(Ableton.track_colour(69), Some("#3c3c3c"));
        assert_eq!(Ableton.track_colour(70), None);
        assert_eq!(Ableton.track_colour(-1), None);
    }

    #[test]
    fn names_lives_bundle_identifier_for_the_app_to_open_sets_with() {
        assert_eq!(Ableton.bundle_ids(), &["com.ableton.live"]);
    }

    #[test]
    fn maps_live_device_class_names_to_saved_structure_display_names() {
        assert_eq!(
            Ableton.device_display_name("InstrumentGroupDevice", "Basic Bell Keys"),
            Some("Instrument Rack".to_string())
        );
        assert_eq!(
            Ableton.device_display_name("OriginalSimpler", "kick.wav"),
            Some("Simpler".to_string())
        );
        assert_eq!(
            Ableton.device_display_name("PluginDevice", "Pro-Q 4"),
            Some("Pro-Q 4".to_string())
        );
    }

    #[test]
    fn matches_live_window_owners_across_macos_and_windows_executables() {
        assert_eq!(Ableton.app_names().first().copied(), Some("Live"));
        assert_eq!(
            Ableton.title_hint("Live", "Song - Ableton Live 12 Suite"),
            Some(TitleHint {
                set_stem: "Song".into()
            })
        );
        assert_eq!(
            Ableton.title_hint("Ableton Live 12 Suite", "Song* - Ableton Live 12 Suite"),
            Some(TitleHint {
                set_stem: "Song".into()
            })
        );
        assert_eq!(
            Ableton.title_hint("Ableton Live 13 Beta.exe", "Song - Ableton Live 13 Beta"),
            Some(TitleHint {
                set_stem: "Song".into()
            })
        );
        assert_eq!(Ableton.title_hint("Live Server", "Song"), None);
        assert_eq!(Ableton.title_hint("Finder", "Song"), None);
    }

    #[test]
    fn maps_ableton_section_tags_to_display_names() {
        assert_eq!(
            Ableton.section_display_name("MasterTrack"),
            Some("Master track")
        );
        assert_eq!(
            Ableton.section_display_name("MainTrack"),
            Some("Main track")
        );
        assert_eq!(
            Ableton.section_display_name("PreHearTrack"),
            Some("Cue / Pre-hear")
        );
        assert_eq!(Ableton.section_display_name("Scenes"), Some("Scenes"));
        assert_eq!(Ableton.section_display_name("Locators"), Some("Locators"));
        assert_eq!(Ableton.section_display_name("Transport"), Some("Transport"));
        assert_eq!(Ableton.section_display_name("UnknownSection"), None);
    }
}
