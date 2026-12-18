//! What Live's own files say about the set it has open: `Log.txt` for the documents it loaded and whether it is
//! running, `Indexer.txt` for the project it is looking at, `Library.cfg` for where the User Library is.
//!
//! Preferences folders by platform:
//! - macOS: `~/Library/Preferences/Ableton/Live <version>/`
//! - Windows: `%APPDATA%\Ableton\Live <version>\Preferences\` (or `<home>\AppData\Roaming\Ableton\Live <version>\Preferences\`)
//! - Linux: `$DIT_ABLETON_PREFS`, `$XDG_CONFIG_HOME/Ableton`, or `~/.config/Ableton` (checking `<version>/Preferences/`
//!   first so Wine prefixes work out of the box, then `<version>/`)
//!
//! A log line is `<local ISO time>: info: <text>`; a run begins with `info: Started: Live <version> Build: <id>` and
//! ends with `info: Live App: GlobalExit(): Start`; every document it opens is `info: Loading document "<path>"`,
//! unescaped; Live also loads the templates and defaults of the User Library and its own install resources as
//! documents, which are not sets. `Indexer.txt` says `info: Configure: CurrentProject: '<project folder>' [Current Project]`
//! a couple of seconds after a load, and names a temporary project for a set that has not been saved.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use dit_core::LogState;

const STARTED: &str = "info: Started: Live ";
const EXIT: &str = "Live App: GlobalExit(): Start";
const LOADING: &str = "info: Loading document \"";
const CURRENT_PROJECT: &str = "Configure: CurrentProject: '";
/// How much of the end of a log is read first; doubled until the last run's start is in it.
const FIRST_CHUNK: u64 = 256 * 1024;

/// A cross-platform normalized path for comparing paths from `Log.txt`, `Indexer.txt`, and `Library.cfg` regardless
/// of slash direction (`/` vs `\`), Windows verbatim prefixes, or drive/folder casing on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NormPath {
    root: PathRoot,
    segments: Vec<String>,
    case_insensitive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathRoot {
    Unix,
    Drive(char),
    Unc(String, String),
    Relative,
}

impl NormPath {
    fn from_str(raw: &str) -> Self {
        let stripped = raw
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_string));
        let text = stripped.as_deref().unwrap_or(raw);
        let bytes = text.as_bytes();
        let (root, rest, case_insensitive) = if let Some(unc_rest) = text.strip_prefix(r"\\") {
            let mut parts = unc_rest
                .split(['/', '\\'])
                .filter(|segment| !segment.is_empty());
            let host = parts.next().unwrap_or("").to_lowercase();
            let share = parts.next().unwrap_or("").to_lowercase();
            let segments: Vec<String> = parts
                .filter(|segment| *segment != ".")
                .map(str::to_lowercase)
                .collect();
            return NormPath {
                root: PathRoot::Unc(host, share),
                segments,
                case_insensitive: true,
            };
        } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            (PathRoot::Drive(drive), &text[2..], true)
        } else if text.starts_with('/') || text.starts_with('\\') {
            (PathRoot::Unix, text, cfg!(windows))
        } else {
            (PathRoot::Relative, text, cfg!(windows))
        };

        let segments = rest
            .split(['/', '\\'])
            .filter(|segment| !segment.is_empty() && *segment != ".")
            .map(|segment| {
                if case_insensitive {
                    segment.to_lowercase()
                } else {
                    segment.to_string()
                }
            })
            .collect();

        NormPath {
            root,
            segments,
            case_insensitive,
        }
    }

    fn from_path(path: &Path) -> Self {
        Self::from_str(&path.to_string_lossy())
    }

    fn starts_with(&self, prefix: &NormPath) -> bool {
        if self.root != prefix.root || self.segments.len() < prefix.segments.len() {
            return false;
        }
        let fold = self.case_insensitive || prefix.case_insensitive;
        self.segments.iter().zip(&prefix.segments).all(|(a, b)| {
            if fold {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        })
    }

    fn join_segment(&self, segment: &str) -> Self {
        let mut joined = self.clone();
        joined.segments.push(if joined.case_insensitive {
            segment.to_lowercase()
        } else {
            segment.to_string()
        });
        joined
    }

    fn parent(&self) -> Option<Self> {
        if self.segments.is_empty() {
            return None;
        }
        let mut parent = self.clone();
        parent.segments.pop();
        Some(parent)
    }

    fn same_as(&self, other: &NormPath) -> bool {
        self.root == other.root
            && self.segments.len() == other.segments.len()
            && self.starts_with(other)
    }

    fn has_segment_ci(&self, target: &str) -> bool {
        self.segments
            .iter()
            .any(|segment| segment.eq_ignore_ascii_case(target))
    }
}

/// Environment overrides consulted when locating Ableton's preferences folder for a `home` directory.
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Debug, Default)]
struct PrefsEnv {
    #[cfg(any(target_os = "windows", test))]
    appdata: Option<PathBuf>,
    #[cfg(any(target_os = "windows", test))]
    userprofile: Option<PathBuf>,
    #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
    xdg_config_home: Option<PathBuf>,
    #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
    home_env: Option<PathBuf>,
    #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
    ableton_prefs: Option<PathBuf>,
}

#[cfg(any(not(target_os = "macos"), test))]
impl PrefsEnv {
    #[cfg(not(target_os = "macos"))]
    fn from_process() -> Self {
        let non_empty = |key: &str| {
            std::env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        PrefsEnv {
            #[cfg(any(target_os = "windows", test))]
            appdata: non_empty("APPDATA"),
            #[cfg(any(target_os = "windows", test))]
            userprofile: non_empty("USERPROFILE"),
            #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
            xdg_config_home: non_empty("XDG_CONFIG_HOME"),
            #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
            home_env: non_empty("HOME"),
            #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
            ableton_prefs: non_empty("DIT_ABLETON_PREFS"),
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn push_unique(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    let norm = NormPath::from_path(&candidate);
    if !dirs
        .iter()
        .any(|existing| NormPath::from_path(existing).same_as(&norm))
    {
        dirs.push(candidate);
    }
}

/// Candidate folders under which Live stores `Live <version>` preferences directories on macOS.
#[cfg(any(target_os = "macos", test))]
fn macos_preferences_dirs(home: &Path) -> Vec<PathBuf> {
    vec![home.join("Library/Preferences/Ableton")]
}

/// Candidate folders under which Live stores `Live <version>` preferences directories on Windows:
/// `%APPDATA%\Ableton` when `home` is the active user profile (or contains `%APPDATA%`), plus
/// `<home>\AppData\Roaming\Ableton`.
#[cfg(any(target_os = "windows", test))]
fn windows_preferences_dirs(home: &Path, env: &PrefsEnv) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home_norm = NormPath::from_path(home);
    if let Some(appdata) = &env.appdata {
        let appdata_norm = NormPath::from_path(appdata);
        let matches_profile = env
            .userprofile
            .as_deref()
            .is_some_and(|profile| NormPath::from_path(profile).same_as(&home_norm));
        if matches_profile || appdata_norm.starts_with(&home_norm) {
            push_unique(&mut dirs, appdata.join("Ableton"));
        }
    }
    push_unique(
        &mut dirs,
        home.join("AppData").join("Roaming").join("Ableton"),
    );
    dirs
}

/// Candidate folders under which Live stores `Live <version>` preferences directories on Linux:
/// `$DIT_ABLETON_PREFS` if set, `$XDG_CONFIG_HOME/Ableton` when `home` matches `$HOME` (or contains
/// `$XDG_CONFIG_HOME`), and `<home>/.config/Ableton`.
#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn linux_preferences_dirs(home: &Path, env: &PrefsEnv) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(override_dir) = &env.ableton_prefs {
        push_unique(&mut dirs, override_dir.clone());
    }
    let home_norm = NormPath::from_path(home);
    if let Some(xdg) = &env.xdg_config_home {
        let xdg_norm = NormPath::from_path(xdg);
        let matches_home = env
            .home_env
            .as_deref()
            .is_some_and(|env_home| NormPath::from_path(env_home).same_as(&home_norm));
        if matches_home || xdg_norm.starts_with(&home_norm) {
            push_unique(&mut dirs, xdg.join("Ableton"));
        }
    }
    push_unique(&mut dirs, home.join(".config").join("Ableton"));
    dirs
}

/// Candidate parent directories containing `Live <version>` folders for `home` on the current OS.
fn preferences_dirs(home: &Path) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        macos_preferences_dirs(home)
    }
    #[cfg(target_os = "windows")]
    {
        windows_preferences_dirs(home, &PrefsEnv::from_process())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        linux_preferences_dirs(home, &PrefsEnv::from_process())
    }
}

/// Default parent of `User Library` when `Library.cfg` does not move it:
/// `~/Documents/Ableton` on Windows, `~/Music/Ableton` on macOS and Linux.
fn default_user_library_root(home: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        home.join("Documents").join("Ableton")
    }
    #[cfg(not(target_os = "windows"))]
    {
        home.join("Music").join("Ableton")
    }
}

#[cfg(test)]
pub(crate) fn test_prefs_version_dir(home: &Path, version: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Preferences/Ableton").join(version)
    }
    #[cfg(target_os = "windows")]
    {
        home.join("AppData")
            .join("Roaming")
            .join("Ableton")
            .join(version)
            .join("Preferences")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        home.join(".config").join("Ableton").join(version)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Release {
    Beta(u32),
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    numbers: Vec<u32>,
    release: Release,
}

/// The version in `Live 12.4.6` or `Live 13.0b26`, to compare versions numerically with betas before their release.
fn version_of(name: &str) -> Option<Version> {
    let rest = name.strip_prefix("Live ")?;
    let (core, release) = match rest.split_once('b') {
        Some((core, beta)) => (core, Release::Beta(beta.parse().ok()?)),
        None => (rest, Release::Final),
    };
    let mut numbers: Vec<u32> = core
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    if numbers.is_empty() {
        return None;
    }
    while numbers.len() > 1 && numbers.last() == Some(&0) {
        numbers.pop();
    }
    Some(Version { numbers, release })
}

/// Resolves a `Live <version>` directory to the folder holding `Log.txt`, `Indexer.txt`, and `Library.cfg`:
/// on Windows (and Wine prefixes), Live places those files inside a nested `Preferences` subfolder.
fn resolve_version_dir(version_dir: PathBuf) -> PathBuf {
    let nested = version_dir.join("Preferences");
    if nested.is_dir() { nested } else { version_dir }
}

/// The newest `Live <version>` preferences folder under `home`, if Live has ever run there.
pub(crate) fn live_folder(home: &Path) -> Option<PathBuf> {
    live_folder_in(&preferences_dirs(home))
}

fn live_folder_in(roots: &[PathBuf]) -> Option<PathBuf> {
    roots
        .iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flat_map(|entries| entries.flatten())
        .filter_map(|entry| {
            let version = version_of(entry.file_name().to_str()?)?;
            entry.path().is_dir().then(|| (version, entry.path()))
        })
        .max()
        .map(|(_, path)| resolve_version_dir(path))
}

/// The User Library: `<ProjectPath>/User Library` from `Library.cfg`'s `UserLibrary`, which a producer may have
/// moved, else Live's platform default (`Documents\Ableton\User Library` on Windows, `Music/Ableton/User Library`
/// elsewhere).
pub(crate) fn user_library(home: &Path) -> PathBuf {
    let configured = live_folder(home)
        .and_then(|folder| std::fs::read_to_string(folder.join("Library.cfg")).ok())
        .and_then(|text| library_root(&text));
    configured
        .unwrap_or_else(|| default_user_library_root(home))
        .join("User Library")
}

/// The `ProjectPath` inside the `UserLibrary` element of a `Library.cfg`.
fn library_root(cfg: &str) -> Option<PathBuf> {
    let user_library = &cfg[cfg.find("<UserLibrary>")?..];
    let user_library = &user_library[..user_library.find("</UserLibrary>")?];
    let value = &user_library
        [user_library.find("<ProjectPath Value=\"")? + "<ProjectPath Value=\"".len()..];
    let raw = &value[..value.find('"')?];
    Some(PathBuf::from(crate::parse::decode_entities(raw).as_ref()))
}

/// The folders `Library.cfg`'s `UserFolderInfoList` names: the places the producer keeps projects and samples.
pub(crate) fn user_folders(cfg: &str) -> Vec<PathBuf> {
    let Some(start) = cfg.find("<UserFolderInfoList>") else {
        return Vec::new();
    };
    let list = &cfg[start..];
    let list = &list[..list.find("</UserFolderInfoList>").unwrap_or(list.len())];
    list.split("<UserFolderInfo ")
        .skip(1)
        .filter_map(|entry| {
            let at = entry.find(" Path=\"")? + " Path=\"".len();
            let end = entry[at..].find('"')?;
            let raw = &entry[at..at + end];
            Some(PathBuf::from(crate::parse::decode_entities(raw).as_ref()))
        })
        .collect()
}

pub(crate) fn project_roots(home: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(folder) = live_folder(home) else {
        return Ok(Vec::new());
    };
    match std::fs::read_to_string(folder.join("Library.cfg")) {
        Ok(cfg) => Ok(user_folders(&cfg)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The end of `path` from the start of the last run in it: the tail is read in doubling chunks until a `Started:`
/// line is in it (or the whole file is), so a log of megabytes costs what its last run does.
pub(crate) fn last_run(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut chunk = FIRST_CHUNK;
    loop {
        let from = len.saturating_sub(chunk);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        (&mut file).take(len - from).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        if let Some(at) = text.rfind(STARTED) {
            let line = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
            return Ok(text[line..].to_string());
        }
        if from == 0 {
            return Ok(text.into_owned());
        }
        chunk *= 2;
    }
}

/// The end of `path`, whatever it holds.
fn tail(path: &Path, bytes: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(bytes)))?;
    let mut out = Vec::new();
    file.read_to_end(&mut out)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn stamp(line: &str) -> &str {
    line.split(' ').next().unwrap_or("")
}

fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
    let (bytes, suf) = (s.as_bytes(), suffix.as_bytes());
    bytes.len() >= suf.len() && bytes[bytes.len() - suf.len()..].eq_ignore_ascii_case(suf)
}

fn strip_ascii_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    ends_with_ascii_ci(s, suffix).then(|| &s[..s.len() - suffix.len()])
}

fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    let (bytes, pre) = (s.as_bytes(), prefix.as_bytes());
    bytes.len() >= pre.len() && bytes[..pre.len()].eq_ignore_ascii_case(pre)
}

/// Whether `path` points inside Live's own application bundle or installation resources rather than a producer's set:
/// macOS `.app` bundles, `App-Resources`, `Resources/Builtin`, or Windows `ProgramData/Ableton` / `Program Files/Ableton`.
fn is_app_resource(path: &NormPath) -> bool {
    let has_app_bundle = path
        .segments
        .iter()
        .take(path.segments.len().saturating_sub(1))
        .any(|segment| segment.len() > 4 && ends_with_ascii_ci(segment, ".app"));
    if has_app_bundle || path.has_segment_ci("app-resources") {
        return true;
    }
    path.segments.windows(2).any(|pair| {
        (pair[0].eq_ignore_ascii_case("resources") && pair[1].eq_ignore_ascii_case("builtin"))
            || ((pair[0].eq_ignore_ascii_case("programdata")
                || pair[0].eq_ignore_ascii_case("program files")
                || pair[0].eq_ignore_ascii_case("program files (x86)"))
                && pair[1].eq_ignore_ascii_case("ableton"))
    })
}

/// Whether `path` is a built-in template Live loads for a new unsaved set (e.g. `DefaultLiveSet.als` inside
/// `Resources/Builtin/Templates` or `App-Resources/Builtin/Templates`).
fn is_builtin_template(path: &NormPath) -> bool {
    is_app_resource(path) && path.has_segment_ci("templates")
}

/// Extracts the project folder from an `Indexer.txt` `Configure: CurrentProject: '<folder>' [Current Project]` line.
fn current_project_from_line(line: &str) -> Option<(&str, &str)> {
    let at = line.find(CURRENT_PROJECT)? + CURRENT_PROJECT.len();
    let rest = &line[at..];
    let end = rest.rfind("' [").or_else(|| rest.rfind('\''))?;
    Some((stamp(line), &rest[..end]))
}

/// What the last run of a log says. `run` is the log from its `Started:` line; `indexer` is any tail of
/// `Indexer.txt`; `library` is the User Library, whose templates and defaults Live loads as documents.
///
/// A load of a template (in the User Library or Live's built-in resources) is a new unsaved set, so the set is none;
/// a load of any other file of the library, or of something inside Live's own install/app bundle, is Live's own and
/// says nothing. When `Indexer.txt` names a project after the last load that is not the set's folder, Live has moved
/// on (to a temporary project, say) and the set is none too.
pub(crate) fn parse_log(run: &str, indexer: &str, library: &Path) -> LogState {
    let mut state = LogState::default();
    let mut set_norm: Option<NormPath> = None;
    let mut loaded_at = "";
    let mut started = false;
    let library_norm = NormPath::from_path(library);
    let templates_norm = library_norm.join_segment("Templates");
    for line in run.lines() {
        if line.contains(STARTED) {
            started = true;
            state = LogState {
                running: true,
                set: None,
            };
            set_norm = None;
        } else if line.contains(EXIT) {
            state.running = false;
        } else if let Some(at) = line.find(LOADING) {
            let rest = &line[at + LOADING.len()..];
            let Some(end) = rest.rfind('"') else { continue };
            let raw = &rest[..end];
            let norm = NormPath::from_str(raw);
            if norm.starts_with(&templates_norm) || is_builtin_template(&norm) {
                state.set = None;
                set_norm = None;
            } else if norm.starts_with(&library_norm) || is_app_resource(&norm) {
                continue;
            } else {
                state.set = Some(PathBuf::from(raw));
                set_norm = Some(norm);
                loaded_at = stamp(line);
            }
        }
    }
    if !started {
        return LogState::default();
    }
    let current = indexer.lines().rev().find_map(|line| {
        current_project_from_line(line).map(|(at, path)| (at, NormPath::from_str(path)))
    });
    if let (Some(norm), Some((at, project))) = (&set_norm, current)
        && at > loaded_at
        && norm
            .parent()
            .as_ref()
            .is_none_or(|parent| !parent.same_as(&project))
    {
        state.set = None;
    }
    state
}

pub(crate) fn log_open_set(home: &Path) -> io::Result<LogState> {
    let Some(folder) = live_folder(home) else {
        return Ok(LogState::default());
    };
    let run = match last_run(&folder.join("Log.txt")) {
        Ok(run) => run,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LogState::default()),
        Err(error) => return Err(error),
    };
    let indexer = tail(&folder.join("Indexer.txt"), FIRST_CHUNK).unwrap_or_default();
    Ok(parse_log(&run, &indexer, &user_library(home)))
}

/// Whether the last run's script slots list `dit` as a control surface. Live prints every slot on each document
/// load (`MidiRemoteScript 3 [Control Surface="None" ...]`); the last group of them is what is on now. `None` when
/// the last run printed none.
pub(crate) fn script_enabled(home: &Path) -> io::Result<Option<bool>> {
    let Some(folder) = live_folder(home) else {
        return Ok(None);
    };
    let run = match last_run(&folder.join("Log.txt")) {
        Ok(run) => run,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(slots_enabled(&run))
}

fn slots_enabled(run: &str) -> Option<bool> {
    let mut seen = Vec::new();
    let mut surfaces = Vec::new();
    for line in run.lines().rev() {
        let Some(at) = line.find("MidiRemoteScript ") else {
            continue;
        };
        let rest = &line[at + "MidiRemoteScript ".len()..];
        let slot = rest.split(' ').next().unwrap_or("");
        if seen.contains(&slot) {
            break;
        }
        seen.push(slot);
        if let Some(name) = rest.split("Control Surface=\"").nth(1) {
            surfaces.push(name.split('"').next().unwrap_or("").to_string());
        }
    }
    (!seen.is_empty()).then(|| surfaces.iter().any(|name| name == "dit"))
}

/// Whether a window owner name (macOS app name, Windows/Linux process stem with or without `.exe`) belongs to
/// Ableton Live: exact `"Live"` or `"Ableton Live"` (and versioned names like `"Ableton Live 12 Suite"`).
pub(crate) fn owner_matches(owner: &str) -> bool {
    let trimmed = owner.trim();
    let stem = strip_ascii_suffix_ci(trimmed, ".exe").unwrap_or(trimmed);
    stem.eq_ignore_ascii_case("Live")
        || stem.eq_ignore_ascii_case("Ableton Live")
        || (stem.len() > "Ableton Live ".len() && starts_with_ascii_ci(stem, "Ableton Live "))
}

/// What a window title names: the set's file name without `.als`, the decoration Live adds removed. Handles
/// macOS and Windows titles (`Song`, `Song.als`, `Song*`, `Song [Song Project]`, `Song - Ableton Live 12 Suite`)
/// and answers none for a title that is only the application's name.
pub(crate) fn title_stem(title: &str) -> Option<String> {
    let mut name = title.trim();
    if let Some(at) = name.find(" - Ableton Live") {
        name = &name[..at];
    }
    name = name.trim().trim_end_matches('*').trim();
    if name.ends_with(']')
        && let Some(at) = name.rfind(" [")
    {
        name = &name[..at];
    }
    let name = name.trim().trim_end_matches('*').trim();
    let name = strip_ascii_suffix_ci(name, ".als").unwrap_or(name).trim();
    let bare = ["", "Live", "Ableton Live", "Untitled"];
    (!bare.contains(&name) && !name.starts_with("Ableton Live ")).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIBRARY: &str = "/Users/me/Music/Ableton/User Library";

    /// Lines as Live 12.4.6 wrote them, with the home folder and project names replaced.
    const RUN: &str = "\
2026-10-19T15:23:05.844156: info: Started: Live 12.4.6 Build: 2026-09-10_0de5c8fa9a
2026-10-19T15:55:17.212842: info: Loading document \"/Users/me/Documents/Ableton/30 covers/roses Project/roses.als\"
2026-10-19T15:57:22.720616: info: Loading document \"/Users/me/Music/Ableton/User Library/Templates/Default sr3 postreset.als\"
2026-10-19T15:57:26.007381: info: Loading document \"/Users/me/Music/Ableton/User Library/Defaults/Creating Tracks/MIDI Track/Default MIDI Track.als\"
2026-10-19T17:33:45.095817: info: Default App: Command-line arguments: 
  Document locations:
    file:///Users/me/Documents/Ableton/30%20covers/yes%20crj%20Project/yes%20crj.als
2026-10-19T17:33:45.735145: info: Loading document \"/Users/me/Documents/Ableton/30 covers/yes crj Project/yes crj.als\"
";

    const INDEXER: &str = "\
2026-10-19T16:54:07.442301: info: Configure: CurrentProject: '/Users/me/Documents/Ableton/30 covers/other Project' [Current Project]
2026-10-19T17:33:47.876186: info: Configure: CurrentProject: '/Users/me/Documents/Ableton/30 covers/yes crj Project' [Current Project]
";

    fn state(run: &str, indexer: &str) -> LogState {
        parse_log(run, indexer, Path::new(LIBRARY))
    }

    fn set(path: &str) -> Option<PathBuf> {
        Some(PathBuf::from(path))
    }

    #[test]
    fn the_last_real_load_is_the_open_set() {
        let state = state(RUN, INDEXER);
        assert!(state.running);
        assert_eq!(
            state.set,
            set("/Users/me/Documents/Ableton/30 covers/yes crj Project/yes crj.als")
        );
    }

    #[test]
    fn a_template_load_after_the_set_is_a_new_unsaved_set_and_default_track_loads_say_nothing() {
        let run = RUN.lines().take(4).collect::<Vec<_>>().join("\n");
        assert_eq!(
            state(&run, "").set,
            None,
            "the template came after roses.als"
        );
        let defaults_only = RUN
            .lines()
            .enumerate()
            .filter(|(at, _)| matches!(at, 0 | 1 | 3))
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            state(&defaults_only, "").set,
            set("/Users/me/Documents/Ableton/30 covers/roses Project/roses.als")
        );
    }

    #[test]
    fn indexer_naming_another_project_after_the_load_means_live_moved_on() {
        let temp = format!(
            "{INDEXER}2026-10-19T17:50:18.049360: info: Configure: CurrentProject: '/Users/me/Music/Ableton/Live Recordings/2026-10-19 175017 Temp Project' [Current Project]\n"
        );
        assert_eq!(state(RUN, &temp).set, None);
        // An older indexer line for another project does not count.
        let older = "2026-10-19T16:54:07.442301: info: Configure: CurrentProject: '/x/Other Project' [Current Project]\n";
        assert!(state(RUN, older).set.is_some());
    }

    #[test]
    fn global_exit_ends_the_run_and_no_started_line_is_not_running() {
        let ended =
            format!("{RUN}2026-10-20T12:24:08.375621: info: Live App: GlobalExit(): Start\n");
        let state = state(&ended, INDEXER);
        assert!(!state.running);
        assert!(state.set.is_some());
        assert_eq!(
            super::parse_log("", "", Path::new(LIBRARY)),
            LogState::default()
        );
    }

    #[test]
    fn last_run_reads_from_the_last_started_line_in_a_big_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Log.txt");
        let old = "2026-10-17T16:24:20.761721: info: Started: Live 12.4.6 Build: x\nold line\n";
        let filler = "2026-10-18T00:00:00.000000: info: MemoryUsage: V: 505 GB\n".repeat(20_000);
        std::fs::write(&path, format!("{old}{filler}{RUN}")).unwrap();

        let run = last_run(&path).unwrap();

        assert!(run.starts_with("2026-10-19T15:23:05.844156: info: Started:"));
        assert!(!run.contains("old line"));
        assert!(state(&run, INDEXER).set.is_some());
    }

    #[test]
    fn the_user_library_is_where_library_cfg_says_else_the_default() {
        let cfg = "<UserLibrary>\n<LibraryProject Id=\"0\">\n<ProjectPath Value=\"/Volumes/Samples/Ableton\" />\n</LibraryProject>\n</UserLibrary>\n<UserFolderInfoList><UserFolderInfo Path=\"/Users/me/Documents\" /></UserFolderInfoList>";
        assert_eq!(
            library_root(cfg),
            Some(PathBuf::from("/Volumes/Samples/Ableton"))
        );
        assert_eq!(library_root("<Ableton/>"), None);

        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            user_library(home.path()),
            default_user_library_root(home.path()).join("User Library")
        );
        let folder = test_prefs_version_dir(home.path(), "Live 12.4.6");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(test_prefs_version_dir(home.path(), "Live 9.7.7")).unwrap();
        std::fs::write(folder.join("Library.cfg"), cfg).unwrap();
        assert_eq!(live_folder(home.path()), Some(folder));
        assert_eq!(
            user_library(home.path()),
            PathBuf::from("/Volumes/Samples/Ableton/User Library")
        );

        let beta = test_prefs_version_dir(home.path(), "Live 13.0b26");
        std::fs::create_dir_all(&beta).unwrap();
        assert_eq!(live_folder(home.path()), Some(beta));
    }

    #[test]
    fn windows_log_and_indexer_handle_drive_letters_mixed_slashes_and_builtin_paths() {
        let library = Path::new("D:/Users/me/Documents/Ableton/User Library");
        let run = "\
2026-11-24T17:51:40.679825: info: Started: Live 12.4.15 Build: 2026-10-16_0bfbf08671\r\n\
2026-11-24T17:52:35.678374: info: Loading document \"C:\\ProgramData\\Ableton\\Live 12 Suite\\Resources\\Builtin\\Templates\\DefaultLiveSet.als\"\r\n\
2026-11-24T17:55:17.212842: info: Loading document \"D:\\Users\\me\\Documents\\Ableton\\Don't Stop Project\\Don't Stop.als\"\r\n\
2026-11-24T17:56:00.000000: info: Loading document \"C:\\ProgramData\\Ableton\\Live 12 Suite\\Resources\\Builtin\\Defaults\\Creating Tracks\\MIDI Track\\Default MIDI Track.als\"\r\n\
2026-11-24T17:56:05.000000: info: Loading document \"d:\\users\\me\\documents\\ableton\\User Library\\Defaults\\Audio Track.als\"\r\n";
        let indexer = "\
2026-11-24T17:56:10.000000: info: Configure: CurrentProject: 'd:/Users/me/Documents/Ableton\\Don't Stop Project' [Current Project]\r\n";

        let state = parse_log(run, indexer, library);
        assert!(state.running);
        assert_eq!(
            state.set,
            Some(PathBuf::from(
                r"D:\Users\me\Documents\Ableton\Don't Stop Project\Don't Stop.als"
            ))
        );

        // Opening a built-in default template after a real set clears the open set (File -> New Live Set).
        let after_new = format!(
            "{run}2026-11-24T18:00:00.000000: info: Loading document \"C:\\ProgramData\\Ableton\\Live 12 Suite\\Resources\\Builtin\\Templates\\DefaultLiveSet.als\"\r\n"
        );
        assert_eq!(parse_log(&after_new, indexer, library).set, None);

        // Indexer switching to a Temp Project after the load clears the open set.
        let moved_on = format!(
            "{indexer}2026-11-24T18:05:00.000000: info: Configure: CurrentProject: 'D:/Users/me/Documents/Ableton/Live Recordings\\2026-11-24 180500 Temp Project' [Current Project]\r\n"
        );
        assert_eq!(parse_log(run, &moved_on, library).set, None);
    }

    #[test]
    fn preferences_dirs_resolve_for_macos_windows_and_linux() {
        let mac_home = Path::new("/Users/me");
        assert_eq!(
            macos_preferences_dirs(mac_home),
            vec![PathBuf::from("/Users/me/Library/Preferences/Ableton")]
        );

        let win_home = Path::new(r"C:\Users\me");
        let win_env = PrefsEnv {
            appdata: Some(PathBuf::from(r"D:\Roaming")),
            userprofile: Some(PathBuf::from(r"c:\users\me")),
            ..PrefsEnv::default()
        };
        assert_eq!(
            windows_preferences_dirs(win_home, &win_env),
            vec![
                PathBuf::from(r"D:\Roaming").join("Ableton"),
                win_home.join("AppData").join("Roaming").join("Ableton"),
            ]
        );
        // An isolated temp home does not pick up another profile's %APPDATA%.
        let isolated = Path::new(r"C:\Temp\isolated-home");
        assert_eq!(
            windows_preferences_dirs(isolated, &win_env),
            vec![isolated.join("AppData").join("Roaming").join("Ableton")]
        );

        let linux_home = Path::new("/home/me");
        let linux_env = PrefsEnv {
            ableton_prefs: Some(PathBuf::from(
                "/home/me/.wine/drive_c/users/me/AppData/Roaming/Ableton",
            )),
            xdg_config_home: Some(PathBuf::from("/home/me/.xdg")),
            home_env: Some(PathBuf::from("/home/me")),
            ..PrefsEnv::default()
        };
        assert_eq!(
            linux_preferences_dirs(linux_home, &linux_env),
            vec![
                PathBuf::from("/home/me/.wine/drive_c/users/me/AppData/Roaming/Ableton"),
                PathBuf::from("/home/me/.xdg/Ableton"),
                PathBuf::from("/home/me/.config/Ableton"),
            ]
        );
    }

    #[test]
    fn live_folder_in_prefers_nested_preferences_dir_when_present() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("Live 12.4.15").join("Preferences");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(live_folder_in(&[root.path().to_path_buf()]), Some(nested));
    }

    #[test]
    fn the_user_folder_list_is_read_from_library_cfg() {
        let cfg = "<UserFolderInfoList>\n<UserFolderInfo Id=\"613\" Path=\"/Users/me/Documents/Ableton\" DisplayName=\"Ableton\" IconName=\"\" />\n<UserFolderInfo Id=\"616\" Path=\"/Users/me/Downloads\" DisplayName=\"Downloads\" />\n</UserFolderInfoList><Other><UserFolderInfo Path=\"/ignored\"/></Other>";
        assert_eq!(
            user_folders(cfg),
            [
                PathBuf::from("/Users/me/Documents/Ableton"),
                PathBuf::from("/Users/me/Downloads")
            ]
        );
        assert!(user_folders("<Ableton/>").is_empty());
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(version_of("Live 12.4.6") > version_of("Live 9.7.7"));
        assert!(version_of("Live 12.10.0") > version_of("Live 12.9.9"));
        assert!(version_of("Live 13.0b26") > version_of("Live 12.4.6"));
        assert!(version_of("Live 13.0b26") > version_of("Live 13.0b2"));
        assert!(version_of("Live 13.0") > version_of("Live 13.0b26"));
        assert!(version_of("Live 13.0.0") > version_of("Live 13.0b26"));
        assert!(version_of("Live 13.0.1b1") > version_of("Live 13.0.0"));
        assert!(version_of("Live 13.0.1") > version_of("Live 13.0.1b1"));
        assert_eq!(version_of("Crash"), None);
        assert_eq!(version_of("Live 13.0b"), None);
        assert_eq!(version_of("Live 13.0b1.2"), None);
        assert_eq!(version_of("Live 13.b1"), None);
    }

    #[test]
    fn the_script_is_enabled_when_the_last_group_of_slots_lists_it() {
        let off = "\
  MidiRemoteScript 0 [Control Surface=\"None\" Input=\"None\" Output=\"None\"]
  MidiRemoteScript 1 [Control Surface=\"Komplete_Kontrol_S_Mk2\" Input=\"None\" Output=\"None\"]
  MidiRemoteScript 2 [Control Surface=\"None\" Input=\"None\" Output=\"None\"]
";
        let on = off.replace("Komplete_Kontrol_S_Mk2", "dit");
        assert_eq!(slots_enabled(off), Some(false));
        assert_eq!(slots_enabled(&on), Some(true));
        assert_eq!(
            slots_enabled(&format!("{on}later line\n{off}")),
            Some(false),
            "the last group counts"
        );
        assert_eq!(slots_enabled("nothing"), None);
    }

    #[test]
    fn library_cfg_paths_unescape_xml_entities() {
        let cfg = "<UserLibrary><ProjectPath Value=\"/Volumes/R&amp;B/Ableton&#32;Lib\" /></UserLibrary>\
<UserFolderInfoList><UserFolderInfo Id=\"1\" Path=\"/Users/me/Drum &amp; Bass/Sets\" /></UserFolderInfoList>";
        assert_eq!(
            library_root(cfg),
            Some(PathBuf::from("/Volumes/R&B/Ableton Lib"))
        );
        assert_eq!(
            user_folders(cfg),
            [PathBuf::from("/Users/me/Drum & Bass/Sets")]
        );
    }

    #[test]
    fn titles_lose_their_decoration() {
        for title in [
            "yes crj",
            "yes crj.als",
            "yes crj*",
            "yes crj [yes crj Project]",
            "yes crj - Ableton Live 12 Suite",
        ] {
            assert_eq!(title_stem(title).as_deref(), Some("yes crj"), "{title}");
        }
        assert_eq!(
            title_stem("Song [WIP] [Song Project] - Ableton Live 12 Suite").as_deref(),
            Some("Song [WIP]")
        );
        for title in ["", "Live", "Ableton Live 12 Suite", "  "] {
            assert_eq!(title_stem(title), None, "{title}");
        }
    }

    #[test]
    fn non_ascii_utf8_titles_owners_and_paths_do_not_panic() {
        // "Über" is 5 bytes (4 chars) where `len - 4` falls inside the leading 2-byte UTF-8 char.
        assert_eq!(title_stem("Über").as_deref(), Some("Über"));
        assert_eq!(title_stem("Über.ALS").as_deref(), Some("Über"));
        assert_eq!(
            title_stem("日本語 - Ableton Live 12 Suite").as_deref(),
            Some("日本語")
        );
        assert!(!owner_matches("Über"));
        assert!(!owner_matches("日本語.exe"));
        assert!(!owner_matches("日本語テストアプリ"));

        let run = "\
2026-11-24T17:51:40.000000: info: Started: Live 12.4.15 Build: x\n\
2026-11-24T17:55:00.000000: info: Loading document \"C:\\Users\\me\\Über\\日本語.als\"\n";
        let state = parse_log(
            run,
            "",
            Path::new(r"C:\Users\me\Documents\Ableton\User Library"),
        );
        assert_eq!(
            state.set,
            Some(PathBuf::from(r"C:\Users\me\Über\日本語.als"))
        );
    }
}
