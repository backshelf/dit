//! The app's side of the local IPC connection: one running instance, one listener, a [`Handler`]
//! that answers.
//!
//! The instance that holds `dit.sock.lock` owns the endpoint for `dit.sock` (a private Unix
//! domain socket on Unix, or a current-user Windows named pipe on Windows).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Write};
use std::path::Path;
use std::sync::Arc;

use crate::IpcError;
use crate::protocol::{Body, Done, Frame, Op, Request, Run, Stream as WireStream, VERSION};
use crate::transport::{AcceptLoop, Listener, Stream};
use crate::wire::{MAX_REQUEST_BYTES, read_line, write_line};

/// What the app does for a client.
pub trait Handler: Send + Sync + 'static {
    /// Runs the command line `run` and returns how it ended. Whatever it writes to `stderr` reaches the client at
    /// once, so a command that waits on a person (the sign-in code) can show it while it waits.
    fn run(&self, run: Run, stderr: &mut dyn Write) -> Done;

    /// Shows the panel: a second instance has asked to hand off to this one.
    fn show_panel(&self);
}

/// The right to answer on a local IPC endpoint: the instance lock held, the listener bound.
#[must_use = "the server answers only once serve is called"]
pub struct Server {
    listener: Listener,
    lock: File,
}

impl Server {
    /// Takes the instance lock beside `path` and binds the private local IPC endpoint for it.
    /// `None` when another instance holds the lock: the caller is the second instance and should
    /// [`Client::show_panel`] on `path`, then exit.
    ///
    /// [`Client::show_panel`]: crate::Client::show_panel
    pub fn claim(path: &Path) -> Result<Option<Server>, IpcError> {
        let (parent, name) = path.parent().zip(path.file_name()).ok_or_else(|| {
            IpcError::Protocol(format!("{} is not a socket path", path.display()))
        })?;
        fs::create_dir_all(parent)
            .map_err(|e| IpcError::io(format!("create {}", parent.display()), e))?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        let lock_path = parent.join(lock_name);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| IpcError::io(format!("open {}", lock_path.display()), e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => {
                return Err(IpcError::io(format!("lock {}", lock_path.display()), error));
            }
        }
        let listener = Listener::bind(path)?;
        Ok(Some(Server { listener, lock }))
    }

    /// Answers clients through `handler` on a thread of its own, a thread for each connection, until the
    /// returned [`Serving`] is dropped.
    pub fn serve(self, handler: Arc<dyn Handler>) -> Serving {
        let accept = self.listener.serve(handler, connection);
        Serving {
            _accept: accept,
            _lock: self.lock,
        }
    }
}

/// A running server. Dropping it stops accepting, tears down the endpoint, and only then releases
/// the instance lock (field drop order), so a successor never has its fresh endpoint removed by
/// its predecessor.
pub struct Serving {
    _accept: AcceptLoop,
    _lock: File,
}

/// Answers a client's requests until it hangs up. A write that fails ends the connection: the client is gone.
fn connection(handler: &dyn Handler, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    loop {
        let line: serde_json::Value = match read_line(&mut reader, MAX_REQUEST_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => return,
            Err(error) => {
                let _ = write_line(&mut writer, &refusal(0, error.to_string()));
                return;
            }
        };
        let id = line.get("id").and_then(|id| id.as_u64()).unwrap_or(0);
        let version = line.get("v").and_then(|v| v.as_u64());
        if version != Some(u64::from(VERSION)) {
            let message = format!(
                "The dit app speaks protocol {VERSION}; this dit speaks {}. Update the older one, or quit the \
                 app to run dit without it.",
                version.map_or_else(|| "none".to_string(), |v| v.to_string())
            );
            if write_line(&mut writer, &refusal(id, message)).is_err() {
                return;
            }
            continue;
        }
        let answered = match serde_json::from_value::<Request>(line) {
            Ok(request) => answer(handler, request, &mut writer),
            Err(error) => write_line(&mut writer, &refusal(id, error.to_string())),
        };
        if answered.is_err() {
            return;
        }
    }
}

fn answer(handler: &dyn Handler, request: Request, writer: &mut Stream) -> io::Result<()> {
    let id = request.id;
    match request.body {
        Body::Op { op: Op::Ping } => write_line(writer, &Frame::Ok { id, ok: true }),
        Body::Op { op: Op::ShowPanel } => {
            handler.show_panel();
            write_line(writer, &Frame::Ok { id, ok: true })
        }
        Body::Run(run) => {
            let mut stderr = StderrFrames {
                writer,
                id,
                carry: Vec::new(),
            };
            let done = handler.run(run, &mut stderr);
            stderr.finish()?;
            write_line(writer, &Frame::Done { id, done })
        }
    }
}

fn refusal(id: u64, error: String) -> Frame {
    Frame::Error { id, error }
}

/// A command's stderr as frames: one for each write, holding back the end of a character a write split.
struct StderrFrames<'a> {
    writer: &'a mut Stream,
    id: u64,
    carry: Vec<u8>,
}

impl StderrFrames<'_> {
    fn send(&mut self, upto: usize) -> io::Result<()> {
        if upto == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&self.carry[..upto]).into_owned();
        self.carry.drain(..upto);
        write_line(
            self.writer,
            &Frame::Stderr {
                id: self.id,
                stream: WireStream::Stderr,
                text,
            },
        )
    }

    /// Sends what is held back: the command is over, so the rest of a split character never comes.
    fn finish(&mut self) -> io::Result<()> {
        self.send(self.carry.len())
    }
}

impl Write for StderrFrames<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.carry.extend_from_slice(buf);
        let whole = match std::str::from_utf8(&self.carry) {
            Ok(_) => self.carry.len(),
            // A character cut short at the end waits for its rest; bytes that are wrong go out as they are.
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => self.carry.len(),
        };
        self.send(whole)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Probe peer liveness with an empty stderr frame when no buffered bytes are pending so
        // long-running commands detect a Ctrl-C'd / disconnected IPC client promptly.
        if self.carry.is_empty() {
            write_line(
                self.writer,
                &Frame::Stderr {
                    id: self.id,
                    stream: WireStream::Stderr,
                    text: String::new(),
                },
            )?;
        }
        self.writer.flush()
    }
}
