//! Unix domain socket transport for `dit-ipc`.

use std::fs::{self, DirBuilder};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::IpcError;
use crate::server::Handler;

/// A bidirectional byte stream over a Unix domain socket.
pub(crate) struct Stream(UnixStream);

impl Stream {
    /// Connects to the Unix domain socket at `path`, returning `Ok(None)` when nothing listens.
    pub(crate) fn connect(path: &Path) -> Result<Option<Self>, IpcError> {
        match UnixStream::connect(path) {
            Ok(stream) => Ok(Some(Stream(stream))),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(IpcError::io(
                format!("connect to the dit app at {}", path.display()),
                error,
            )),
        }
    }

    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Stream)
    }

    pub(crate) fn set_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0
            .set_read_timeout(timeout)
            .and_then(|()| self.0.set_write_timeout(timeout))
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// A bound Unix domain socket listener.
pub(crate) struct Listener {
    listener: UnixListener,
    path: PathBuf,
}

impl Listener {
    /// Binds a private (mode 0600) Unix domain socket at `path`.
    pub(crate) fn bind(path: &Path) -> Result<Self, IpcError> {
        let listener =
            bind_private(path).map_err(|e| IpcError::io(format!("bind {}", path.display()), e))?;
        Ok(Listener {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// Spawns the accept thread, handing each accepted stream to `on_connection`.
    pub(crate) fn serve(
        self,
        handler: Arc<dyn Handler>,
        on_connection: fn(&dyn Handler, Stream),
    ) -> AcceptLoop {
        let stop = Arc::new(AtomicBool::new(false));
        let accepting = {
            let stop = stop.clone();
            let listener = self.listener;
            thread::spawn(move || accept(&listener, &handler, &stop, on_connection))
        };
        AcceptLoop {
            path: self.path,
            stop,
            accepting: Some(accepting),
        }
    }
}

/// Running accept loop; dropping it wakes `accept`, joins the thread and unlinks the socket.
pub(crate) struct AcceptLoop {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl Drop for AcceptLoop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // A blocked accept returns for a connection; this one is only there to be that.
        let _ = UnixStream::connect(&self.path);
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Binds the socket with no moment at which another user could connect: it is made inside a directory only this
/// user can enter, given its mode there, and renamed into place, which also replaces a stale socket in one step.
fn bind_private(path: &Path) -> io::Result<UnixListener> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let parent = path.parent().unwrap_or(Path::new("."));
    let staging = parent.join(format!(".{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    DirBuilder::new().mode(0o700).create(&staging)?;
    let bound = (|| {
        let staged = staging.join("s");
        let listener = UnixListener::bind(&staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
        fs::rename(&staged, path)?;
        Ok(listener)
    })();
    let _ = fs::remove_dir_all(&staging);
    bound
}

fn accept(
    listener: &UnixListener,
    handler: &Arc<dyn Handler>,
    stop: &AtomicBool,
    on_connection: fn(&dyn Handler, Stream),
) {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match stream {
            Ok(stream) => {
                let handler = handler.clone();
                thread::spawn(move || on_connection(&*handler, Stream(stream)));
            }
            // A connection that fell over before it was accepted is not the listener's end.
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}
