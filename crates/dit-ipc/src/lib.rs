//! The local IPC channel between the `dit` command line and the dit app.
//!
//! While the app runs it is the only process that touches the system keyring and the only one that
//! records saves and pushes, so the cli hands it the command line and prints what comes back: the
//! same text, `--json` bytes and exit code as a local run, with no token ever crossing IPC. With
//! nothing listening the cli runs the command itself.
//!
//! The wire is in [`protocol`]; [`Client`] is the cli's side and [`Server`] the app's, which
//! answers through a [`Handler`]. The transport is a Unix domain socket on Unix and a
//! current-user Windows named pipe on Windows.

mod protocol;

#[cfg(any(unix, windows))]
mod client;
#[cfg(any(unix, windows))]
mod server;
#[cfg(unix)]
#[path = "transport_unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "transport_windows.rs"]
mod transport;
#[cfg(any(unix, windows))]
mod wire;

use std::io;
use std::path::PathBuf;

use thiserror::Error;

pub use protocol::{Body, Done, Env, Frame, Op, Request, Run, Stream, VERSION};

#[cfg(any(unix, windows))]
pub use client::{Client, OP_TIMEOUT};
#[cfg(any(unix, windows))]
pub use server::{Handler, Server, Serving};
#[cfg(windows)]
pub use transport::pipe_name;

/// The socket's name beside the user config; the lock file that guards it adds `.lock`.
const SOCKET_FILE: &str = "dit.sock";

/// `dit/dit.sock` in the platform's config folder (`~/Library/Application Support` on macOS,
/// `%APPDATA%` on Windows, `$XDG_CONFIG_HOME` on Linux), or `dit.sock` inside `DIT_CONFIG_DIR`
/// when set. `None` when the platform has no config folder.
pub fn default_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DIT_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join(SOCKET_FILE));
    }
    dirs::config_dir().map(|dir| dir.join("dit").join(SOCKET_FILE))
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    /// The server did not run the request: it speaks another version, or could not read it.
    #[error("{0}")]
    Refused(String),
    /// The server hung up before the command ended.
    #[error("The dit app closed the connection before the command finished.")]
    Closed,
    /// The other side sent something that is not this protocol.
    #[error("Unexpected answer from the dit app: {0}")]
    Protocol(String),
}

#[cfg(any(unix, windows))]
impl IpcError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        IpcError::Io {
            context: context.into(),
            source,
        }
    }
}
