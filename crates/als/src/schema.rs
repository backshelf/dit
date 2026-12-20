//! Ableton Live 10–13 schema dialect tables, colour palette, time signatures, scales, and device names.
//!
//! Owns stateless lookup tables and decoders shared by both `als` IR parsing and `dit-daw-ableton`.

/// The 70 colours Live 10 and later offer for tracks and clips (five rows of fourteen).
pub const LIVE_PALETTE: [&str; 70] = [
    "#ff94a6", "#ffa529", "#cc9927", "#f7f47c", "#bffb00", "#1aff2f", "#25ffa8", "#5cffe8",
    "#8bc5ff", "#5480e4", "#92a7ff", "#d86ce4", "#e553a0", "#ffffff", "#ff3636", "#f66c03",
    "#99724b", "#fff034", "#87ff67", "#3dc300", "#00bfaf", "#19e9ff", "#10a4ee", "#007dc0",
    "#886ce4", "#b677c6", "#ff39d4", "#d0d0d0", "#e2675a", "#ffa374", "#d3ad71", "#edffae",
    "#d2e498", "#bad074", "#9bc48d", "#d4fde1", "#cdf1f8", "#b9c1e3", "#cdbbe4", "#ae98e5",
    "#e5dce1", "#a9a9a9", "#c6928b", "#b78256", "#99836a", "#bfba69", "#a6be00", "#7db04d",
    "#88c2ba", "#9bb3c4", "#85a5c2", "#8393cc", "#a595b5", "#bf9fbe", "#bc7196", "#7b7b7b",
    "#af3333", "#a95131", "#724f41", "#dbc300", "#85961f", "#539f31", "#0a9c8e", "#236384",
    "#1a2f96", "#2f52a2", "#624bad", "#a34bad", "#cc2e6e", "#3c3c3c",
];

/// Twelve pitch-class root note names (`0` = C .. `11` = B).
pub const ROOT_NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Rack device element names across Live 10–13.
pub const RACK_TAGS: [&str; 4] = [
    "InstrumentGroupDevice",
    "AudioEffectGroupDevice",
    "MidiEffectGroupDevice",
    "DrumGroupDevice",
];

/// Third-party plugin host device element names across Live 10–13.
pub const PLUGIN_HOST_TAGS: [&str; 3] = ["PluginDevice", "AuPluginDevice", "VstPluginDevice"];

/// Live packs a time signature into one integer: `(numerator - 1) + 99 * log2(denominator)`.
const TIME_SIGNATURE_STEP: i64 = 99;

/// Live supports denominators 1, 2, 4, 8, and 16 (`0..=4` doublings).
const MAX_DENOMINATOR_STEPS: i64 = 4;

const LIVE_10: u32 = 10;

const DEVICE_DISPLAY_NAMES: [(&str, &str); 29] = [
    ("AudioEffectGroupDevice", "Audio Effect Rack"),
    ("AutoFilter2", "Auto Filter"),
    ("AutoPan", "Auto Pan"),
    ("BeatRepeat", "Beat Repeat"),
    ("ChannelEq", "Channel EQ"),
    ("Chorus2", "Chorus-Ensemble"),
    ("Compressor2", "Compressor"),
    ("Corpus", "Corpus"),
    ("DrumGroupDevice", "Drum Rack"),
    ("Eq8", "EQ Eight"),
    ("FilterEQ3", "EQ Three"),
    ("Flanger", "Phaser-Flanger"),
    ("GlueCompressor", "Glue Compressor"),
    ("InstrumentGroupDevice", "Instrument Rack"),
    ("InstrumentImpulse", "Impulse"),
    ("InstrumentVector", "Wavetable"),
    ("MidiEffectGroupDevice", "MIDI Effect Rack"),
    ("MultiSampler", "Sampler"),
    ("MultibandDynamics", "Multiband Dynamics"),
    ("OriginalSimpler", "Simpler"),
    ("Operator", "Operator"),
    ("Pitch", "Pitch"),
    ("Redux2", "Redux"),
    ("Reverb", "Reverb"),
    ("Saturator", "Saturator"),
    ("StereoGain", "Utility"),
    ("Tuner", "Tuner"),
    ("UltraAnalog", "Analog"),
    ("Vocoder", "Vocoder"),
];

const LIVE_12_SCALE_NAMES: [&str; 15] = [
    "Major",
    "Minor",
    "Dorian",
    "Mixolydian",
    "Lydian",
    "Phrygian",
    "Locrian",
    "Diminished",
    "Whole-half",
    "Whole Tone",
    "Minor Blues",
    "Minor Pentatonic",
    "Major Pentatonic",
    "Harmonic Minor",
    "Melodic Minor",
];

/// Returns the `#rrggbb` colour for a normalized Live palette index `0..70`.
pub fn palette_color(index: i64) -> Option<&'static str> {
    LIVE_PALETTE.get(usize::try_from(index).ok()?).copied()
}

/// Normalizes a Live `Color` (Live 11+) or shifted `ColorIndex` (Live 10) into `0..70`.
pub fn normalize_color_index(element: &str, value: i64, live_major: Option<u32>) -> Option<u8> {
    let idx = match element {
        "Color" => value,
        "ColorIndex" if live_major == Some(LIVE_10) => live_10_palette_index(value)?,
        _ => return None,
    };
    if (0..LIVE_PALETTE.len() as i64).contains(&idx) {
        u8::try_from(idx).ok()
    } else {
        None
    }
}

/// Returns the `#rrggbb` colour for a track `Color` or Live 10 `ColorIndex` element.
pub fn track_color(element: &str, value: i64, live_major: Option<u32>) -> Option<&'static str> {
    normalize_color_index(element, value, live_major).and_then(|idx| palette_color(i64::from(idx)))
}

/// Maps Live 10's shifted `ColorIndex` (`140..=199` and `278..=287`) into `0..70`.
fn live_10_palette_index(value: i64) -> Option<i64> {
    match value {
        140..=199 => Some(value - 140),
        278..=287 => Some(value - 218),
        _ => None,
    }
}

/// Decodes Live's packed time signature integer into `(numerator, denominator)`.
///
/// `201` decodes to `(4, 4)`, `302` decodes to `(6, 8)`. Returns `None` if out of range.
pub fn decode_packed_time_signature(encoded: i64) -> Option<(u32, u32)> {
    if !(0..(MAX_DENOMINATOR_STEPS + 1) * TIME_SIGNATURE_STEP).contains(&encoded) {
        return None;
    }
    let numerator = u32::try_from(encoded % TIME_SIGNATURE_STEP + 1).ok()?;
    let denominator = 1_u32.checked_shl(u32::try_from(encoded / TIME_SIGNATURE_STEP).ok()?)?;
    Some((numerator, denominator))
}

/// Decodes a packed time signature string into `"<num>/<den>"` (e.g. `"201"` -> `"4/4"`).
pub fn format_packed_time_signature(value: &str) -> Option<String> {
    let encoded: i64 = value.trim().parse().ok()?;
    let (num, den) = decode_packed_time_signature(encoded)?;
    Some(format!("{num}/{den}"))
}

/// Decodes a root note index (`0..12`) into its pitch-class name (`"C"`..`"B"`).
pub fn decode_root_note(index: u32) -> Option<&'static str> {
    ROOT_NOTE_NAMES.get(usize::try_from(index).ok()?).copied()
}

/// Decodes a Live 12+ numeric scale index into its scale name when known.
pub fn scale_name_from_index(index: u32) -> Option<&'static str> {
    LIVE_12_SCALE_NAMES
        .get(usize::try_from(index).ok()?)
        .copied()
}

/// Extracts the Ableton Live major product version (e.g. `10`, `11`, `12`, `13`) from the root
/// `<Ableton Creator="..." MinorVersion="..."/>` attributes.
pub fn parse_live_major(creator: Option<&str>, minor_version: Option<&str>) -> Option<u32> {
    let from_creator = creator
        .and_then(|c| c.strip_prefix("Ableton Live "))
        .and_then(leading_number);
    from_creator.or_else(|| {
        let minor = minor_version?;
        minor.split_once('.')?.0.parse().ok()
    })
}

fn leading_number(text: &str) -> Option<u32> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

/// Returns the Ableton UI display name for a built-in device XML element name.
pub fn device_display_name(element: &str) -> String {
    DEVICE_DISPLAY_NAMES
        .iter()
        .find(|(name, _)| *name == element)
        .map_or_else(
            || split_on_capitals(element),
            |(_, shown)| (*shown).to_string(),
        )
}

/// Returns the display name for a device given its XML/Live `class_name` and reported `name`.
///
/// Third-party plugin hosts keep `name`; built-in devices and racks map through [`device_display_name`].
pub fn device_class_display_name(class_name: &str, name: &str) -> String {
    if class_name.is_empty() || PLUGIN_HOST_TAGS.contains(&class_name) {
        name.to_string()
    } else {
        device_display_name(class_name)
    }
}

/// Splits a PascalCase element name on word boundaries (`GlueCompressor` -> `Glue Compressor`).
pub fn split_on_capitals(element: &str) -> String {
    let chars: Vec<char> = element.chars().collect();
    let mut out = String::with_capacity(element.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        let previous = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1).copied();
        let after_lower_or_digit =
            previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
        let ends_a_run_of_capitals = previous.is_some_and(|p| p.is_ascii_uppercase())
            && next.is_some_and(|n| n.is_ascii_lowercase());
        if c.is_ascii_uppercase() && (after_lower_or_digit || ends_a_run_of_capitals) {
            out.push(' ');
        }
        out.push(c);
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_live_10_and_11_plus_palette_colors() {
        assert_eq!(track_color("Color", 0, Some(12)), Some("#ff94a6"));
        assert_eq!(track_color("Color", 69, Some(11)), Some("#3c3c3c"));
        assert_eq!(track_color("Color", 70, Some(12)), None);
        assert_eq!(track_color("ColorIndex", 140, Some(10)), Some("#ff94a6"));
        assert_eq!(track_color("ColorIndex", 199, Some(10)), Some("#dbc300"));
        assert_eq!(track_color("ColorIndex", 278, Some(10)), Some("#85961f"));
        assert_eq!(track_color("ColorIndex", 287, Some(10)), Some("#3c3c3c"));
        assert_eq!(track_color("ColorIndex", 154, Some(12)), None);
    }

    #[test]
    fn decodes_packed_time_signatures() {
        assert_eq!(decode_packed_time_signature(0), Some((1, 1)));
        assert_eq!(decode_packed_time_signature(201), Some((4, 4)));
        assert_eq!(decode_packed_time_signature(302), Some((6, 8)));
        assert_eq!(decode_packed_time_signature(494), Some((99, 16)));
        assert_eq!(decode_packed_time_signature(-1), None);
        assert_eq!(decode_packed_time_signature(495), None);
    }

    #[test]
    fn parses_live_major_from_creator_or_minor_version() {
        assert_eq!(
            parse_live_major(Some("Ableton Live 13.0b26"), None),
            Some(13)
        );
        assert_eq!(parse_live_major(Some("Ableton Live 12.3"), None), Some(12));
        assert_eq!(parse_live_major(None, Some("10.1_434")), Some(10));
        assert_eq!(parse_live_major(None, None), None);
    }

    #[test]
    fn maps_device_display_names() {
        assert_eq!(device_display_name("Eq8"), "EQ Eight");
        assert_eq!(device_display_name("OriginalSimpler"), "Simpler");
        assert_eq!(
            device_display_name("SpectralResonator"),
            "Spectral Resonator"
        );
        assert_eq!(
            device_class_display_name("PluginDevice", "Pro-Q 4"),
            "Pro-Q 4"
        );
    }
}
