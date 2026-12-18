//! The window list as a witness: whether the DAW is running (its windows exist, which needs no permission) and,
//! where the platform exposes titles, the title of its window, which names the set.
//!
//! - macOS: `CGWindowListCopyWindowInfo` with `kCGWindowListOptionAll` (titles need Screen Recording).
//! - Windows: Win32 `EnumWindows` with `GetWindowTextW` and `QueryFullProcessImageNameW` (no extra permission).
//! - Linux: X11 (`wmctrl` / `xprop` + `/proc/<pid>`) with best-effort Wayland compositor (`hyprctl`, `swaymsg`) and
//!   `/proc` process fallback (so DAW running detection still works when titles are restricted).

use std::path::{Path, PathBuf};

use dit_core::{Daw, TitleHint};

/// One window: who owns it and what it is titled. The title may be empty when the OS restricts titles
/// (macOS without Screen Recording, or Wayland compositors that do not expose window lists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub owner: String,
    pub title: String,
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

/// Extracts the executable stem (without directory prefix or `.exe` suffix) from a native or Wine path.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
fn owner_from_exe_path(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_matches('"');
    let name = trimmed.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() {
        return None;
    }
    let stem = strip_ascii_suffix_ci(name, ".exe").unwrap_or(name);
    (!stem.is_empty()).then(|| stem.to_string())
}

#[cfg(target_os = "macos")]
pub fn windows() -> Vec<Window> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::CFString;
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowListOptionAll, kCGWindowName,
        kCGWindowOwnerName,
    };

    let Some(list) = copy_window_info(kCGWindowListOptionAll, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: the keys are CoreGraphics' own constants, alive for the process.
    let (owner_key, title_key) = unsafe {
        (
            CFString::wrap_under_get_rule(kCGWindowOwnerName),
            CFString::wrap_under_get_rule(kCGWindowName),
        )
    };
    let text = |dict: &CFDictionary<CFString, CFType>, key: &CFString| {
        dict.find(key)
            .and_then(|value| value.downcast::<CFString>())
            .map(|text| text.to_string())
            .unwrap_or_default()
    };
    list.iter()
        .map(|item| {
            // SAFETY: each element of the list CoreGraphics returns is a window's info dictionary.
            let dict: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(*item as CFDictionaryRef) };
            Window {
                owner: text(&dict, &owner_key),
                title: text(&dict, &title_key),
            }
        })
        .collect()
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::collections::HashMap;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE, HWND, LPARAM,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible,
    };

    use super::{Window, owner_from_exe_path};

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a valid process handle owned exclusively by this guard.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) fn process_owner(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` returns a handle or null on error.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let handle = OwnedHandle(handle);

        let mut capacity: usize = 512;
        loop {
            let mut buf = vec![0u16; capacity];
            let mut len = buf.len() as u32;
            // SAFETY: `handle.0` is valid, `buf` holds `len` writable UTF-16 code units.
            let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, buf.as_mut_ptr(), &mut len) };
            if ok != 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                return owner_from_exe_path(&path);
            }
            // SAFETY: `GetLastError` reads the thread-local Win32 error code.
            let err = unsafe { GetLastError() };
            if err != ERROR_INSUFFICIENT_BUFFER || capacity >= 32_768 {
                return None;
            }
            capacity *= 2;
        }
    }

    fn window_title(hwnd: HWND) -> String {
        // SAFETY: `hwnd` is a top-level window handle passed by `EnumWindows`.
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        // SAFETY: `buf` has space for `len + 1` UTF-16 code units including the NUL terminator.
        let copied = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }

    struct EnumState {
        owners: HashMap<u32, Option<String>>,
        windows: Vec<Window>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: `lparam` points to the live `EnumState` on `windows()`'s stack for the duration of `EnumWindows`.
        let state = unsafe { &mut *(lparam as *mut EnumState) };
        // SAFETY: `hwnd` is provided by `EnumWindows`.
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid mutable `u32` out-parameter.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == 0 {
            return 1;
        }
        let owner = state
            .owners
            .entry(pid)
            .or_insert_with(|| process_owner(pid))
            .clone();
        if let Some(owner) = owner {
            state.windows.push(Window {
                owner,
                title: window_title(hwnd),
            });
        }
        1
    }

    pub(super) fn windows() -> Vec<Window> {
        let mut state = EnumState {
            owners: HashMap::new(),
            windows: Vec::new(),
        };
        let ptr = (&mut state as *mut EnumState) as LPARAM;
        // SAFETY: `enum_proc` does not unwind and `state` outlives the synchronous `EnumWindows` call.
        unsafe {
            EnumWindows(Some(enum_proc), ptr);
        }
        state.windows
    }
}

#[cfg(target_os = "windows")]
pub fn windows() -> Vec<Window> {
    win32::windows()
}

#[cfg(any(target_os = "linux", test))]
mod linux_parse {
    use super::{Window, owner_from_exe_path};

    /// Extracts a Windows `.exe` stem from a NUL-separated `/proc/<pid>/cmdline` buffer (for Wine/Proton hosts).
    pub(super) fn wine_exe_from_cmdline(cmdline: &[u8]) -> Option<String> {
        cmdline
            .split(|byte| *byte == 0)
            .filter_map(|arg| std::str::from_utf8(arg).ok())
            .find(|arg| arg.len() > 4 && super::ends_with_ascii_ci(arg, ".exe"))
            .and_then(owner_from_exe_path)
    }

    /// Parses `wmctrl -lp` lines: `<wid> <desktop> <pid> <host> <title...>`.
    pub(super) fn parse_wmctrl_output(
        output: &str,
        mut resolve_pid: impl FnMut(u32) -> Option<String>,
    ) -> Vec<Window> {
        fn next_field(input: &str) -> Option<(&str, &str)> {
            let trimmed = input.trim_start();
            if trimmed.is_empty() {
                return None;
            }
            match trimmed.find(char::is_whitespace) {
                Some(at) => Some((&trimmed[..at], &trimmed[at..])),
                None => Some((trimmed, "")),
            }
        }
        let mut windows = Vec::new();
        for line in output.lines() {
            let Some((_, rest)) = next_field(line) else {
                continue;
            };
            let Some((_, rest)) = next_field(rest) else {
                continue;
            };
            let Some((pid_str, rest)) = next_field(rest) else {
                continue;
            };
            let Some((_, rest)) = next_field(rest) else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            let title = rest.trim().to_string();
            if let Some(owner) = resolve_pid(pid) {
                windows.push(Window { owner, title });
            }
        }
        windows
    }

    /// Parses `xprop -root _NET_CLIENT_LIST` into hex window IDs (`0x...`).
    pub(super) fn parse_xprop_client_list(output: &str) -> Vec<String> {
        for line in output.lines() {
            if line.starts_with("_NET_CLIENT_LIST")
                && let Some((_, ids)) = line.split_once('#')
            {
                return ids
                    .split(',')
                    .map(str::trim)
                    .filter(|id| id.starts_with("0x"))
                    .map(str::to_string)
                    .collect();
            }
        }
        let Some((_, ids)) = output.split_once('#') else {
            return Vec::new();
        };
        ids.split(',')
            .map(str::trim)
            .filter(|id| id.starts_with("0x"))
            .map(str::to_string)
            .collect()
    }

    /// Parses `_NET_ACTIVE_WINDOW` from `xprop -root _NET_CLIENT_LIST _NET_ACTIVE_WINDOW`.
    pub(super) fn parse_xprop_active_window(output: &str) -> Option<String> {
        for line in output.lines() {
            if line.starts_with("_NET_ACTIVE_WINDOW")
                && let Some((_, rest)) = line.split_once('#')
            {
                let id = rest.split(',').next().map(str::trim).unwrap_or_default();
                if id.starts_with("0x") && id != "0x0" {
                    return Some(id.to_string());
                }
            }
        }
        None
    }

    /// Caches X11 window metadata across poll ticks so steady-state polls only fork `xprop -id` for
    /// newly opened windows and the currently active window instead of every open X11 window.
    #[derive(Default)]
    pub(super) struct X11WindowCache {
        windows: std::collections::HashMap<String, Option<Window>>,
    }

    impl X11WindowCache {
        pub(super) fn poll(
            &mut self,
            ids: &[String],
            active: Option<&str>,
            mut query: impl FnMut(&str) -> Option<Window>,
        ) -> Vec<Window> {
            let live: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
            self.windows.retain(|id, _| live.contains(id.as_str()));
            for id in ids {
                let needs_refresh = !self.windows.contains_key(id) || active == Some(id.as_str());
                if needs_refresh {
                    let window = query(id);
                    self.windows.insert(id.clone(), window);
                }
            }
            ids.iter()
                .filter_map(|id| self.windows.get(id).and_then(|w| w.clone()))
                .collect()
        }
    }

    fn quoted_values(raw: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut chars = raw.chars();
        while let Some(ch) = chars.next() {
            if ch != '"' {
                continue;
            }
            let mut value = String::new();
            while let Some(inner) = chars.next() {
                if inner == '\\' {
                    if let Some(escaped) = chars.next() {
                        value.push(escaped);
                    }
                } else if inner == '"' {
                    break;
                } else {
                    value.push(inner);
                }
            }
            out.push(value);
        }
        out
    }

    /// Parses `xprop -id <wid> _NET_WM_NAME WM_NAME WM_CLASS _NET_WM_PID`.
    pub(super) fn parse_xprop_window(
        output: &str,
        mut resolve_pid: impl FnMut(u32) -> Option<String>,
    ) -> Option<Window> {
        let mut net_name: Option<String> = None;
        let mut wm_name: Option<String> = None;
        let mut wm_class: Option<String> = None;
        let mut pid: Option<u32> = None;

        for line in output.lines() {
            if let Some((_, rhs)) = line.split_once('=') {
                let key = line.split('(').next().unwrap_or("").trim();
                match key {
                    "_NET_WM_NAME" => {
                        net_name = quoted_values(rhs).into_iter().next();
                    }
                    "WM_NAME" => {
                        wm_name = quoted_values(rhs).into_iter().next();
                    }
                    "WM_CLASS" => {
                        wm_class = quoted_values(rhs).into_iter().last();
                    }
                    "_NET_WM_PID" => {
                        pid = rhs.trim().parse::<u32>().ok();
                    }
                    _ => {}
                }
            }
        }

        let owner = pid.and_then(&mut resolve_pid).or(wm_class)?;
        if owner.is_empty() {
            return None;
        }
        let title = net_name.or(wm_name).unwrap_or_default();
        Some(Window { owner, title })
    }

    /// Parses `hyprctl clients -j` JSON output (Wayland / Hyprland).
    pub(super) fn parse_hyprctl_clients(
        json: &str,
        mut resolve_pid: impl FnMut(u32) -> Option<String>,
    ) -> Vec<Window> {
        let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json)
        else {
            return Vec::new();
        };
        items
            .into_iter()
            .filter_map(|item| {
                let pid = item
                    .get("pid")
                    .and_then(|value| value.as_u64())
                    .and_then(|value| u32::try_from(value).ok());
                let class = item
                    .get("class")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                let owner = pid.and_then(&mut resolve_pid).or(class)?;
                let title = item
                    .get("title")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                Some(Window { owner, title })
            })
            .collect()
    }

    /// Parses `swaymsg -t get_tree` JSON output (Wayland / Sway).
    pub(super) fn parse_sway_tree(
        json: &str,
        mut resolve_pid: impl FnMut(u32) -> Option<String>,
    ) -> Vec<Window> {
        fn walk(
            node: &serde_json::Value,
            resolve_pid: &mut impl FnMut(u32) -> Option<String>,
            out: &mut Vec<Window>,
        ) {
            if let Some(pid) = node
                .get("pid")
                .and_then(|value| value.as_u64())
                .and_then(|value| u32::try_from(value).ok())
            {
                let app_id = node
                    .get("app_id")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                let wm_class = node
                    .get("window_properties")
                    .and_then(|props| props.get("class"))
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                if let Some(owner) = resolve_pid(pid).or(app_id).or(wm_class) {
                    let title = node
                        .get("name")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string();
                    out.push(Window { owner, title });
                }
            }
            for key in ["nodes", "floating_nodes"] {
                if let Some(children) = node.get(key).and_then(|value| value.as_array()) {
                    for child in children {
                        walk(child, resolve_pid, out);
                    }
                }
            }
        }

        let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        walk(&root, &mut resolve_pid, &mut out);
        out
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::process::Command;

    use super::linux_parse::{
        X11WindowCache, parse_hyprctl_clients, parse_sway_tree, parse_wmctrl_output,
        parse_xprop_active_window, parse_xprop_client_list, parse_xprop_window,
        wine_exe_from_cmdline,
    };
    use super::{Window, owner_from_exe_path};

    fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
        let output = Command::new(program).args(args).output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn proc_owner(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let base = format!("/proc/{pid}");
        let exe = fs::read_link(format!("{base}/exe"))
            .ok()
            .and_then(|path| owner_from_exe_path(&path.to_string_lossy()));
        let is_wine = exe.as_deref().is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower == "wine" || lower == "wine64" || lower.starts_with("wine-preloader")
        });
        if is_wine
            && let Ok(cmdline) = fs::read(format!("{base}/cmdline"))
            && let Some(wine_app) = wine_exe_from_cmdline(&cmdline)
        {
            return Some(wine_app);
        }
        if exe.is_some() {
            return exe;
        }
        fs::read_to_string(format!("{base}/comm"))
            .ok()
            .map(|comm| comm.trim().to_string())
            .filter(|comm| !comm.is_empty())
    }

    fn x11_windows(cache: &mut HashMap<u32, Option<String>>) -> Vec<Window> {
        let mut resolve = |pid: u32| cache.entry(pid).or_insert_with(|| proc_owner(pid)).clone();
        if let Some(output) = run_stdout("wmctrl", &["-lp"]) {
            let found = parse_wmctrl_output(&output, &mut resolve);
            if !found.is_empty() {
                return found;
            }
        }
        let Some(root_out) = run_stdout(
            "xprop",
            &["-root", "_NET_CLIENT_LIST", "_NET_ACTIVE_WINDOW"],
        ) else {
            return Vec::new();
        };
        let ids = parse_xprop_client_list(&root_out);
        let active = parse_xprop_active_window(&root_out);
        static X11_CACHE: std::sync::OnceLock<std::sync::Mutex<X11WindowCache>> =
            std::sync::OnceLock::new();
        let mut x11_cache = X11_CACHE
            .get_or_init(|| std::sync::Mutex::new(X11WindowCache::default()))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        x11_cache.poll(&ids, active.as_deref(), |id| {
            let out = run_stdout(
                "xprop",
                &[
                    "-id",
                    id,
                    "_NET_WM_NAME",
                    "WM_NAME",
                    "WM_CLASS",
                    "_NET_WM_PID",
                ],
            )?;
            parse_xprop_window(&out, &mut resolve)
        })
    }

    fn wayland_windows(cache: &mut HashMap<u32, Option<String>>) -> Vec<Window> {
        let mut resolve = |pid: u32| cache.entry(pid).or_insert_with(|| proc_owner(pid)).clone();
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            && let Some(json) = run_stdout("hyprctl", &["clients", "-j"])
        {
            let found = parse_hyprctl_clients(&json, &mut resolve);
            if !found.is_empty() {
                return found;
            }
        }
        if std::env::var_os("SWAYSOCK").is_some()
            && let Some(json) = run_stdout("swaymsg", &["-t", "get_tree"])
        {
            let found = parse_sway_tree(&json, &mut resolve);
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// Best-effort `/proc` scan returning owner-only windows (empty titles) so `is_running` still detects DAWs
    /// on Wayland compositors or minimal X11 sessions where window titles cannot be queried.
    fn proc_fallback_windows() -> Vec<Window> {
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut windows = Vec::new();
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Some(owner) = proc_owner(pid)
                && seen.insert(owner.clone())
            {
                windows.push(Window {
                    owner,
                    title: String::new(),
                });
            }
        }
        windows
    }

    pub(super) fn windows() -> Vec<Window> {
        let mut cache = HashMap::new();
        if std::env::var_os("DISPLAY").is_some() {
            let found = x11_windows(&mut cache);
            if !found.is_empty() {
                return found;
            }
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let found = wayland_windows(&mut cache);
            if !found.is_empty() {
                return found;
            }
        }
        proc_fallback_windows()
    }

    pub(super) fn screen_recording_granted() -> bool {
        let x11_only =
            std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none();
        let known_wayland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            || std::env::var_os("SWAYSOCK").is_some();
        x11_only || known_wayland
    }
}

#[cfg(target_os = "linux")]
pub fn windows() -> Vec<Window> {
    linux::windows()
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn windows() -> Vec<Window> {
    Vec::new()
}

/// Whether window titles of other applications are readable without asking for permission.
#[cfg(target_os = "macos")]
pub fn screen_recording_granted() -> bool {
    core_graphics::access::ScreenCaptureAccess.preflight()
}

#[cfg(target_os = "windows")]
pub fn screen_recording_granted() -> bool {
    true
}

#[cfg(target_os = "linux")]
pub fn screen_recording_granted() -> bool {
    linux::screen_recording_granted()
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn screen_recording_granted() -> bool {
    false
}

/// Whether a window's `owner` (macOS app name, Windows/Linux executable stem with or without `.exe`) matches
/// a DAW `app_name`. Single-word names match exactly (case-insensitively) so `"Live"` does not match unrelated
/// apps like `"Live Server"`; multi-word names like `"Ableton Live"` also match versioned executables such as
/// `"Ableton Live 12 Suite"`.
fn owner_matches_app_name(owner: &str, app_name: &str) -> bool {
    let trimmed = owner.trim();
    let stem = strip_ascii_suffix_ci(trimmed, ".exe").unwrap_or(trimmed);
    if stem.eq_ignore_ascii_case(app_name) {
        return true;
    }
    app_name.contains(' ')
        && stem.len() > app_name.len()
        && starts_with_ascii_ci(stem, app_name)
        && stem.as_bytes()[app_name.len()] == b' '
}

/// Whether any window belongs to one of the DAW's application names.
pub fn is_running(windows: &[Window], daw: &dyn Daw) -> bool {
    windows.iter().any(|window| {
        daw.app_names()
            .iter()
            .any(|name| owner_matches_app_name(&window.owner, name))
    })
}

/// What the DAW's windows say the open set is called. Two windows naming different sets say nothing: the title
/// cannot tell which one is the set.
pub fn hint(windows: &[Window], daw: &dyn Daw) -> Option<TitleHint> {
    let mut found: Option<TitleHint> = None;
    for window in windows {
        let Some(hint) = daw.title_hint(&window.owner, &window.title) else {
            continue;
        };
        match &found {
            Some(other) if *other != hint => return None,
            _ => found = Some(hint),
        }
    }
    found
}

/// The one set among `known` (set files in the repos dit tracks) whose file stem is the hint's. A stem two repos
/// share is ambiguous and names none.
pub fn resolve(hint: &TitleHint, known: &[PathBuf]) -> Option<PathBuf> {
    let mut matches = known.iter().filter(|path| {
        Path::new(path).file_stem().and_then(|stem| stem.to_str()) == Some(hint.set_stem.as_str())
    });
    match (matches.next(), matches.next()) {
        (Some(path), None) => Some(path.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Daw;

    impl dit_core::Daw for Daw {
        fn id(&self) -> &'static str {
            "t"
        }
        fn display_name(&self) -> &'static str {
            "T"
        }
        fn set_extensions(&self) -> &'static [&'static str] {
            &["t"]
        }
        fn managed_subfolders(&self) -> &'static [&'static str] {
            &[]
        }
        fn is_project_folder(&self, _: &Path) -> bool {
            false
        }
        fn find_sets(&self, _: &Path) -> std::io::Result<Vec<PathBuf>> {
            Ok(vec![])
        }
        fn decode(&self, f: &[u8]) -> Result<Vec<u8>, dit_core::DawError> {
            Ok(f.to_vec())
        }
        fn encode(&self, d: &[u8]) -> Result<Vec<u8>, dit_core::DawError> {
            Ok(d.to_vec())
        }
        fn split(&self, _: &[u8]) -> Result<dit_core::tree::Tree, dit_core::DawError> {
            Err(dit_core::DawError::Unsupported)
        }
        fn mask(&self, t: &[u8], _: &mut Vec<String>) -> Vec<u8> {
            t.to_vec()
        }
        fn unmask(&self, t: &[u8], _: &[String]) -> Result<(Vec<u8>, usize), dit_core::DawError> {
            Ok((t.to_vec(), 0))
        }
        fn parse(&self, _: &[u8]) -> Result<dit_core::SetMeta, dit_core::DawError> {
            Err(dit_core::DawError::Unsupported)
        }
        fn list_backups(&self, _: &Path) -> std::io::Result<Vec<dit_core::Backup>> {
            Ok(vec![])
        }
        fn app_names(&self) -> &'static [&'static str] {
            &["Live"]
        }
        fn title_hint(&self, owner: &str, title: &str) -> Option<TitleHint> {
            (owner == "Live" && !title.is_empty()).then(|| TitleHint {
                set_stem: title.to_string(),
            })
        }
    }

    fn window(owner: &str, title: &str) -> Window {
        Window {
            owner: owner.into(),
            title: title.into(),
        }
    }

    #[test]
    fn the_daw_runs_when_a_window_belongs_to_it_title_or_not() {
        assert!(is_running(
            &[window("Finder", "x"), window("Live", "")],
            &Daw
        ));
        assert!(!is_running(&[window("Finder", "x")], &Daw));
        assert!(!is_running(&[], &Daw));
    }

    #[test]
    fn two_windows_naming_different_sets_name_none_and_the_same_set_twice_names_it() {
        let both = [window("Live", "A"), window("Live", "B")];
        assert_eq!(hint(&both, &Daw), None);
        let twice = [
            window("Live", "A"),
            window("Safari", "B"),
            window("Live", "A"),
        ];
        assert_eq!(
            hint(&twice, &Daw),
            Some(TitleHint {
                set_stem: "A".into()
            })
        );
        assert_eq!(hint(&[window("Live", "")], &Daw), None);
    }

    #[test]
    fn a_stem_resolves_to_the_one_known_set_that_has_it() {
        let known = [
            PathBuf::from("/a/Song Project/Song.als"),
            PathBuf::from("/b/Other Project/Other.als"),
        ];
        let song = TitleHint {
            set_stem: "Song".into(),
        };
        assert_eq!(resolve(&song, &known), Some(known[0].clone()));
        assert_eq!(
            resolve(
                &TitleHint {
                    set_stem: "Nope".into()
                },
                &known
            ),
            None
        );
        let shared = [known[0].clone(), PathBuf::from("/c/Song Project/Song.als")];
        assert_eq!(resolve(&song, &shared), None, "ambiguous");
    }

    #[test]
    fn the_window_list_can_be_read_where_there_is_one() {
        // On macOS/Windows/Linux this queries the OS; elsewhere it is empty. Neither may panic.
        let found = windows();
        let granted = screen_recording_granted();
        #[cfg(target_os = "windows")]
        {
            assert!(
                granted,
                "Windows does not require Screen Recording permission"
            );
            for win in &found {
                assert!(!win.owner.is_empty());
                assert!(!win.owner.to_ascii_lowercase().ends_with(".exe"));
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (found, granted);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_process_owner_resolves_the_current_test_executable() {
        let pid = std::process::id();
        let owner = win32::process_owner(pid).expect("current process has an executable name");
        assert!(!owner.is_empty());
        assert!(!owner.to_ascii_lowercase().ends_with(".exe"));
    }

    #[test]
    fn owner_matching_handles_macos_and_versioned_windows_ableton_names() {
        assert_eq!(
            owner_from_exe_path(
                r"C:\ProgramData\Ableton\Live 12 Suite\Program\Ableton Live 12 Suite.exe"
            )
            .as_deref(),
            Some("Ableton Live 12 Suite")
        );
        assert_eq!(
            owner_from_exe_path("/usr/bin/ableton").as_deref(),
            Some("ableton")
        );
        assert_eq!(owner_from_exe_path(""), None);

        assert!(owner_matches_app_name("Live", "Live"));
        assert!(owner_matches_app_name("live.exe", "Live"));
        assert!(!owner_matches_app_name("Live Server", "Live"));
        assert!(owner_matches_app_name(
            "Ableton Live 12 Suite",
            "Ableton Live"
        ));
        assert!(owner_matches_app_name(
            "Ableton Live 13 Beta.exe",
            "Ableton Live"
        ));
        assert!(owner_matches_app_name("Ableton Live", "Ableton Live"));
        assert!(!owner_matches_app_name("Ableton LivePack", "Ableton Live"));

        let ableton = dit_daw_ableton::Ableton;
        let wins = [window(
            "Ableton Live 12 Suite",
            "Canopy* - Ableton Live 12 Suite",
        )];
        assert!(is_running(&wins, &ableton));
        assert_eq!(
            hint(&wins, &ableton),
            Some(TitleHint {
                set_stem: "Canopy".into()
            })
        );
    }

    #[test]
    fn linux_x11_and_wayland_parsers_extract_owner_and_title() {
        assert_eq!(
            linux_parse::wine_exe_from_cmdline(
                b"C:\\ProgramData\\Ableton\\Live 12 Suite\\Program\\Ableton Live 12 Suite.exe\0--flag\0"
            )
            .as_deref(),
            Some("Ableton Live 12 Suite")
        );

        let wmctrl = "\
0x04000001  0 1234 studio Song - Ableton Live 12 Suite\n\
0x04000002  0 5678 studio Terminal\n";
        let parsed = linux_parse::parse_wmctrl_output(wmctrl, |pid| match pid {
            1234 => Some("Ableton Live 12 Suite".into()),
            5678 => Some("alacritty".into()),
            _ => None,
        });
        assert_eq!(
            parsed,
            vec![
                window("Ableton Live 12 Suite", "Song - Ableton Live 12 Suite"),
                window("alacritty", "Terminal"),
            ]
        );

        assert_eq!(
            linux_parse::parse_xprop_client_list(
                "_NET_CLIENT_LIST(WINDOW): window id # 0x2000003, 0x3800007\n"
            ),
            vec!["0x2000003", "0x3800007"]
        );

        let xprop = "\
_NET_WM_NAME(UTF8_STRING) = \"Canopy - Ableton Live 12 Suite\"\n\
WM_CLASS(STRING) = \"live\", \"Ableton Live 12 Suite\"\n\
_NET_WM_PID(CARDINAL) = 4242\n";
        assert_eq!(
            linux_parse::parse_xprop_window(xprop, |_| None),
            Some(window(
                "Ableton Live 12 Suite",
                "Canopy - Ableton Live 12 Suite"
            ))
        );

        let hypr = r#"[{"pid": 100, "class": "live", "title": "Canopy - Ableton Live 12 Suite"}]"#;
        assert_eq!(
            linux_parse::parse_hyprctl_clients(hypr, |pid| {
                (pid == 100).then(|| "Ableton Live 12 Suite".into())
            }),
            vec![window(
                "Ableton Live 12 Suite",
                "Canopy - Ableton Live 12 Suite"
            )]
        );

        let sway = r#"{"nodes":[{"nodes":[{"pid":200,"app_id":"","window_properties":{"class":"Ableton Live 12 Suite"},"name":"Canopy - Ableton Live 12 Suite"}]}]}"#;
        assert_eq!(
            linux_parse::parse_sway_tree(sway, |_| None),
            vec![window(
                "Ableton Live 12 Suite",
                "Canopy - Ableton Live 12 Suite"
            )]
        );
    }

    #[test]
    fn non_ascii_utf8_owners_and_paths_never_panic() {
        assert_eq!(owner_from_exe_path("Über").as_deref(), Some("Über"));
        assert_eq!(
            owner_from_exe_path(r"C:\Apps\日本語.exe").as_deref(),
            Some("日本語")
        );
        assert_eq!(
            owner_from_exe_path(r"C:\Apps\Über.EXE").as_deref(),
            Some("Über")
        );
        assert!(!owner_matches_app_name("Über", "Live"));
        assert!(!owner_matches_app_name("日本語.exe", "Live"));
        assert!(!owner_matches_app_name(
            "日本語テストアプリ",
            "Ableton Live"
        ));
        assert_eq!(
            linux_parse::wine_exe_from_cmdline("C:\\Apps\\Über\0C:\\Apps\\日本語.exe\0".as_bytes())
                .as_deref(),
            Some("日本語")
        );
    }

    #[test]
    fn x11_window_cache_avoids_requerying_inactive_windows_every_tick() {
        let root_out = "_NET_CLIENT_LIST(WINDOW): window id # 0x100, 0x200, 0x300\n\
                        _NET_ACTIVE_WINDOW(WINDOW): window id # 0x200\n";
        let ids = linux_parse::parse_xprop_client_list(root_out);
        let active = linux_parse::parse_xprop_active_window(root_out);
        assert_eq!(ids, vec!["0x100", "0x200", "0x300"]);
        assert_eq!(active.as_deref(), Some("0x200"));

        let mut cache = linux_parse::X11WindowCache::default();
        let mut queries = Vec::new();
        let first = cache.poll(&ids, active.as_deref(), |id| {
            queries.push(id.to_string());
            Some(window("App", &format!("Title {id}")))
        });
        assert_eq!(queries, vec!["0x100", "0x200", "0x300"]);
        assert_eq!(first.len(), 3);

        // Second poll with same windows: ONLY active window `0x200` is re-queried!
        queries.clear();
        let second = cache.poll(&ids, active.as_deref(), |id| {
            queries.push(id.to_string());
            Some(window("App", "Updated Active"))
        });
        assert_eq!(queries, vec!["0x200"]);
        assert_eq!(second[0].title, "Title 0x100");
        assert_eq!(second[1].title, "Updated Active");
        assert_eq!(second[2].title, "Title 0x300");

        // Closed window `0x300` is pruned cleanly.
        queries.clear();
        let remaining = vec!["0x100".to_string(), "0x200".to_string()];
        let third = cache.poll(&remaining, Some("0x200"), |id| {
            queries.push(id.to_string());
            Some(window("App", "Updated Active 2"))
        });
        assert_eq!(queries, vec!["0x200"]);
        assert_eq!(third.len(), 2);
    }
}
