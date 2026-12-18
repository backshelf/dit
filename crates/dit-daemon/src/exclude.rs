//! Generic filename and path exclusion rules shared by project discovery, daemon audio-render
//! detection, and render-engine rules. Pure functions with no network or hub dependency.

use std::path::Path;

/// The extensions of audio files, lowercase and without the leading dot.
pub const AUDIO_EXTENSIONS: [&str; 8] = ["wav", "mp3", "aiff", "aif", "flac", "m4a", "aac", "ogg"];

/// Folders and files never searched for projects or offered as renders, by exact name (casefolded):
/// version control, OS and sync-client folders (macOS `Library` and `Application Support`, Windows
/// `AppData`, `$RECYCLE.BIN`, `RECYCLER`, `System Volume Information`, `ProgramData`, Linux
/// `lost+found`, trash), and DAW managed folders. Names starting with a dot are excluded as a class
/// ([`is_excluded_name`]), covering `.git`, `.Trash`, `.Trash-1000`, `.local`, `.cache`,
/// `.DS_Store`, `.Spotlight-V100`, `.fseventsd` and Dropbox metadata folders.
pub const EXCLUDED_NAMES: [&str; 16] = [
    "node_modules",
    "library",
    "application support",
    "appdata",
    "$recycle.bin",
    "recycler",
    "system volume information",
    "programdata",
    "lost+found",
    "trash",
    "backup",
    "samples",
    "freeze",
    "recorded",
    "ableton project info",
    "ableton",
];

/// Extensions stripped before splitting a filename into words for stem detection.
const KNOWN_EXTENSIONS: [&str; 14] = [
    "wav", "mp3", "aiff", "aif", "flac", "m4a", "aac", "ogg", "als", "alp", "adg", "adv", "agr",
    "wave",
];

/// Whether `extension` (without the dot, any case) is an audio extension.
pub fn is_audio_ext(extension: &str) -> bool {
    AUDIO_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(extension))
}

/// Whether `path` names an audio file, by its extension alone.
pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_audio_ext)
}

fn strip_known_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && KNOWN_EXTENSIONS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(ext)) =>
        {
            stem
        }
        _ => name,
    }
}

/// Splits a name into lowercase words on punctuation, camelCase, and letter/digit boundaries.
fn normalized_words(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut separate = false;
    let mut previous: Option<char> = None;
    for c in strip_known_extension(name).chars() {
        if matches!(c, '\'' | '\u{2019}' | '`') {
            continue;
        }
        if !c.is_alphanumeric() {
            separate = true;
            previous = Some(c);
            continue;
        }
        let boundary = previous.is_some_and(|p| {
            (p.is_lowercase() && c.is_uppercase())
                || (p.is_alphabetic() && c.is_ascii_digit())
                || (p.is_ascii_digit() && c.is_alphabetic())
        });
        if (separate || boundary) && !out.is_empty() {
            out.push(' ');
        }
        separate = false;
        out.extend(c.to_lowercase());
        previous = Some(c);
    }
    out
}

/// Whether a file or folder name is one of a stem export: `Stems`, `stemz`, `Drums (Stems)`,
/// `Bass Stem`, `stem_01`, `BassStem`. Matches when a word of the name is `stem`, `stems`, or
/// `stemz`. A word merely containing one (`system`, `stemmed`) does not match.
pub fn is_stem_name(name: &str) -> bool {
    normalized_words(name)
        .split_whitespace()
        .any(|word| matches!(word, "stem" | "stems" | "stemz"))
}

/// Whether a single path component is excluded on its own, whatever its folder: a dot name, a sync
/// placeholder or temporary file (`*.icloud`, `*.dropbox`, `*.tmp`, `*.~tmp`, `~*`), one of
/// [`EXCLUDED_NAMES`], or a stem name.
pub fn is_excluded_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with('.')
        || lower.starts_with('~')
        || [".icloud", ".dropbox", ".tmp", ".~tmp"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        || EXCLUDED_NAMES.contains(&lower.as_str())
        || is_stem_name(name)
}
