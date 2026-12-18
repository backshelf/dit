//! What a command reads from and writes to outside the repo: the environment it was given, the stream its
//! warnings go to and where it gets a signed-in connection. The terminal's `dit` and the app answering for it
//! build a context each, so a command never reaches for the process's own stderr, environment or Keychain.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use dit_core::remote::{self, Remote, RemoteError, TokenStore, UserConfig};
use dit_core::{Daw, machine};
pub use dit_ipc::Env;

/// The user's home folder, or `DIT_HOME` when set (used by tests on Windows where `dirs::home_dir`
/// queries `SHGetKnownFolderPath` rather than `HOME`).
pub fn home_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DIT_HOME").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::home_dir()
}

/// Where a command gets the user config and a signed-in connection.
pub trait RemoteSource: Send + Sync {
    /// The user config's file.
    fn config_path(&self) -> Result<PathBuf, RemoteError>;

    /// The store the session token is kept in.
    fn tokens(&self) -> Result<Box<dyn TokenStore>, RemoteError>;

    /// The connection the user config and token store give. A config naming no instance is `NoInstance` before the
    /// token store is touched, so a machine never signed in never reaches the Keychain. A sign-in made before
    /// machines had ids gets its id here, so what it pushes names the machine from then on.
    fn open(&self) -> Result<Remote, RemoteError> {
        let path = self.config_path()?;
        let mut config = UserConfig::load(&path)?;
        if config.instance.is_none() {
            return Err(RemoteError::NoInstance);
        }
        config.machine_id = Some(remote::machine_id_at(&path)?);
        Remote::open(&config, self.tokens()?.as_ref())
    }
}

/// The user config in its default place and the system token store: the terminal's own `dit`.
pub struct SystemRemote;

impl RemoteSource for SystemRemote {
    fn config_path(&self) -> Result<PathBuf, RemoteError> {
        UserConfig::default_path()
    }

    fn tokens(&self) -> Result<Box<dyn TokenStore>, RemoteError> {
        remote::system_tokens()
    }
}

/// Callback used to check whether a set file is currently open in the DAW.
pub type IsOpenFn<'a> = dyn Fn(&Path) -> bool + Sync + 'a;

/// Callback returning the path of the set currently open in the DAW, when known by the running app.
pub type OpenSetPathFn<'a> = dyn Fn() -> Option<PathBuf> + Sync + 'a;

/// Callback used to open a set file in the DAW.
pub type OpenInDawFn<'a> = dyn Fn(&Path) -> Result<(), String> + Sync + 'a;

/// One command's surroundings.
pub struct Context<'a> {
    /// The variables the command reads, which are the requester's, not necessarily this process's.
    pub env: Env,
    /// Where warnings and what a person reads mid-command go; stdout stays the result alone.
    pub err: &'a mut dyn Write,
    pub remote: &'a dyn RemoteSource,
    /// Optional override for detecting whether a set file is currently open in the DAW (used by tests).
    /// When `None`, falls back to reading the DAW's own log under [`home_dir`].
    pub is_open: Option<&'a IsOpenFn<'a>>,
    /// Optional provider for the currently open DAW set path (supplied by the running dit app).
    pub open_set_path: Option<&'a OpenSetPathFn<'a>>,
    /// Optional override for opening a set file in the DAW (used by tests).
    /// When `None`, launches the file via the platform's opener.
    pub open_in_daw: Option<&'a OpenInDawFn<'a>>,
    /// What a repo's machine-name lookup has to say, held until [`Context::flush_notes`]: the lookup runs inside a
    /// save, which cannot borrow `err`.
    notes: Arc<Mutex<Vec<String>>>,
}

impl<'a> Context<'a> {
    pub fn new(env: Env, err: &'a mut dyn Write, remote: &'a dyn RemoteSource) -> Self {
        Context {
            env,
            err,
            remote,
            is_open: None,
            open_set_path: None,
            open_in_daw: None,
            notes: Arc::default(),
        }
    }

    /// Whether `path` appears to be currently open in `daw` (checking the injected test override first,
    /// then the daemon's live `open_set_path`, and finally the DAW's own log under [`home_dir`]).
    pub(crate) fn is_file_open(&self, daw: &dyn Daw, path: &Path) -> bool {
        self.snapshot_is_open(daw)(path)
    }

    /// Snapshots open-set detection up front so callers that also borrow `&mut Context` (such as
    /// `sync::pull`'s progress callback) can check whether a path is open without duplicating logic.
    pub(crate) fn snapshot_is_open(&self, daw: &dyn Daw) -> Box<dyn Fn(&Path) -> bool + '_> {
        if let Some(check) = self.is_open {
            return Box::new(move |path| check(path));
        }
        let open_path = self
            .open_set_path
            .and_then(|get_open| get_open())
            .or_else(|| {
                home_dir()
                    .and_then(|home| daw.log_open_set(&home).ok())
                    .filter(|state| state.running)
                    .and_then(|state| state.set)
            });
        Box::new(move |path| {
            open_path
                .as_deref()
                .is_some_and(|open| paths_match(open, path))
        })
    }

    /// Launches `path` in the DAW (using the injected override when set, otherwise the OS file opener).
    pub(crate) fn open_file(&self, path: &Path) -> Result<(), String> {
        if let Some(open) = self.open_in_daw {
            return open(path);
        }
        launch_in_os(path)
    }

    /// A line on stderr. A stderr that cannot be written to is not a reason to fail the command.
    pub fn say(&mut self, line: impl std::fmt::Display) {
        self.tell(line);
    }

    /// A line on stderr, and whether it was written. A command that runs on after its reader has gone (a backfill
    /// the terminal started) learns from this that nobody is watching.
    pub fn tell(&mut self, line: impl std::fmt::Display) -> bool {
        writeln!(self.err, "{line}").is_ok()
    }

    /// Probes whether the stderr sink (for example an IPC client stream) is still connected.
    pub fn err_alive(&mut self) -> bool {
        self.err.flush().is_ok()
    }

    /// Who commits: `DIT_AUTHOR`, else `USER` (falling back to `USERNAME` on Windows), else `unknown`.
    pub fn author(&self) -> String {
        [&self.env.author, &self.env.user]
            .into_iter()
            .flatten()
            .find(|value| !value.is_empty())
            .cloned()
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// The name saves are recorded under: the user config's, else `DIT_MACHINE`, else the host name. It is looked up
    /// when the first save of the repo is recorded: a command that records none never reads the user config. A
    /// config that does not load leaves the config out, with one note for [`Context::flush_notes`], so no local
    /// command fails on it.
    pub fn saving_machine(&self) -> impl Fn() -> String + Send + Sync + 'static {
        let name = OnceLock::new();
        let from_env = self.env.machine.clone();
        let config = self.remote.config_path().ok();
        let notes = self.notes.clone();
        move || {
            name.get_or_init(|| machine_name(config.as_deref(), from_env.as_deref(), &notes))
                .clone()
        }
    }

    /// Writes the notes a machine-name lookup left. Call after anything that records a save.
    pub fn flush_notes(&mut self) {
        let notes = std::mem::take(&mut *self.notes.lock().unwrap_or_else(|e| e.into_inner()));
        for note in notes {
            self.say(note);
        }
    }
}

fn machine_name(
    config: Option<&Path>,
    from_env: Option<&str>,
    notes: &Mutex<Vec<String>>,
) -> String {
    let Some(path) = config else {
        return machine::resolve(None, from_env);
    };
    match UserConfig::load(path) {
        Ok(config) => config.machine_with(from_env),
        Err(error) => {
            let name = machine::resolve(None, from_env);
            notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!(
                    "warning: {}; recording saves as {name} instead",
                    one_line(&error.to_string())
                ));
            name
        }
    }
}

/// A parse error as one line: its message without the source excerpt the TOML parser draws under it.
fn one_line(error: &str) -> String {
    error
        .lines()
        .filter(|line| !line.contains('|'))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Compares two filesystem paths, canonicalising when possible and normalising separators,
/// Windows verbatim prefixes (`\\?\`), and platform case-sensitivity.
pub(crate) fn paths_match(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let text = resolved.to_string_lossy();
        let stripped = text
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| text.strip_prefix(r"\\?\").map(str::to_string))
            .unwrap_or_else(|| text.into_owned());
        let unified = stripped.replace('\\', "/");
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            unified.to_lowercase()
        } else {
            unified
        }
    };
    norm(a) == norm(b)
}

/// Opens `path` using the platform's file opener so the associated DAW opens the set.
fn launch_in_os(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| error.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("open exited with {status}"))
        }
    }
    #[cfg(target_os = "windows")]
    {
        // `explorer.exe` launches `.als` with its registered DAW without invoking `cmd.exe`.
        let _child = Command::new("explorer.exe")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _child = Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn author_from(lookup: impl Fn(&str) -> Option<String>) -> String {
        let mut sink = std::io::sink();
        let cx = Context::new(Env::from_lookup(lookup), &mut sink, &SystemRemote);
        cx.author()
    }

    #[test]
    fn author_prefers_dit_author_then_user_then_username_then_unknown() {
        assert_eq!(
            author_from(|k| match k {
                "DIT_AUTHOR" => Some("ada".into()),
                "USER" => Some("unix".into()),
                "USERNAME" => Some("win".into()),
                _ => None,
            }),
            "ada"
        );
        assert_eq!(
            author_from(|k| match k {
                "USER" => Some("unix".into()),
                "USERNAME" => Some("win".into()),
                _ => None,
            }),
            "unix"
        );
        assert_eq!(
            author_from(|k| match k {
                "USERNAME" => Some("win".into()),
                _ => None,
            }),
            "win"
        );
        assert_eq!(
            author_from(|k| match k {
                "USER" => Some(String::new()),
                "USERNAME" => Some("win".into()),
                _ => None,
            }),
            "win"
        );
        assert_eq!(author_from(|_| None), "unknown");
    }

    #[test]
    fn is_file_open_honors_open_set_path_from_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let open_set = dir.path().join("Song.als");
        let other_set = dir.path().join("Other.als");
        std::fs::write(&open_set, b"x").unwrap();
        std::fs::write(&other_set, b"y").unwrap();

        let mut sink = std::io::sink();
        let open_fn = || Some(open_set.clone());
        let mut cx = Context::new(Env::default(), &mut sink, &SystemRemote);
        cx.open_set_path = Some(&open_fn);

        let reg = dit_daws::registry();
        let daw = reg.by_id("ableton").unwrap();
        assert!(cx.is_file_open(daw, &open_set));
        assert!(!cx.is_file_open(daw, &other_set));
        assert!(cx.snapshot_is_open(daw)(&open_set));
    }
}
