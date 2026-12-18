#![cfg(any(unix, windows))]
//! Local IPC over a temp path: what a client and a server say to each other, and who may own the
//! endpoint (a private Unix domain socket on Unix, a current-user named pipe on Windows).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dit_ipc::{Client, Done, Env, Handler, IpcError, Run, Server, Serving, VERSION};
use tempfile::TempDir;

/// A folder with a path short enough for a Unix socket: macOS allows 103 bytes, and `$TMPDIR`
/// there is half of that. On Windows, named pipes hash the path so the default temp dir works.
fn short_dir() -> TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .prefix("dit")
            .tempdir_in("/tmp")
            .unwrap()
    }
    #[cfg(windows)]
    {
        tempfile::Builder::new().prefix("dit").tempdir().unwrap()
    }
}

fn socket_in(dir: &TempDir) -> PathBuf {
    dir.path().join("dit").join("dit.sock")
}

fn run(argv: &[&str]) -> Run {
    Run {
        cwd: "/some/project".into(),
        env: Env {
            author: Some("ada".into()),
            user: None,
            machine: Some("studio".into()),
        },
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
    }
}

/// Answers a command with what it was given, after writing two stderr lines. The second waits for the client to
/// have read the first, which only a server that streams stderr can get past.
struct Echo {
    seen_first: Mutex<Receiver<()>>,
    panels: AtomicUsize,
}

impl Handler for Echo {
    fn run(&self, run: Run, stderr: &mut dyn Write) -> Done {
        writeln!(stderr, "first").unwrap();
        let streamed = self
            .seen_first
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .is_ok();
        writeln!(stderr, "second").unwrap();
        Done {
            stdout: format!(
                "{} {:?} {:?} {}\n",
                run.cwd.display(),
                run.env.author,
                run.env.machine,
                run.argv.join(" ")
            ),
            code: if streamed { 3 } else { 99 },
            refusal: Some("nope".into()),
        }
    }

    fn show_panel(&self) {
        self.panels.fetch_add(1, Ordering::SeqCst);
    }
}

/// A stderr that tells the handler when its first line has arrived.
struct Tell {
    collected: Vec<u8>,
    first: Option<Sender<()>>,
}

impl Write for Tell {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.collected.extend_from_slice(buf);
        if let Some(first) = self.first.take() {
            let _ = first.send(());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serve(path: &Path) -> (Serving, Arc<Echo>, Sender<()>) {
    let (release, seen_first) = mpsc::channel();
    let echo = Arc::new(Echo {
        seen_first: Mutex::new(seen_first),
        panels: AtomicUsize::new(0),
    });
    let serving = Server::claim(path)
        .unwrap()
        .expect("nothing else holds the lock")
        .serve(echo.clone());
    (serving, echo, release)
}

#[cfg(unix)]
mod raw {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::mpsc::{self, Receiver};

    pub struct RawClient(UnixStream);

    impl RawClient {
        pub fn connect(path: &Path) -> Self {
            RawClient(UnixStream::connect(path).unwrap())
        }

        pub fn exchange_line(&mut self, request: &str) -> String {
            writeln!(self.0, "{request}").unwrap();
            let mut answer = String::new();
            BufReader::new(&self.0).read_line(&mut answer).unwrap();
            answer
        }
    }

    pub fn spawn_single_reply(path: &Path, reply: &'static str) -> std::thread::JoinHandle<()> {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            writeln!(stream, "{reply}").unwrap();
        })
    }

    /// A listener that accepts connections and never answers them, like an app whose threads are
    /// wedged.
    pub struct Wedged {
        _listener: UnixListener,
        _held: Receiver<UnixStream>,
    }

    pub fn wedged(path: &Path) -> Wedged {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(path).unwrap();
        let accepting = listener.try_clone().unwrap();
        let (held, held_streams) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in accepting.incoming().flatten() {
                if held.send(stream).is_err() {
                    return;
                }
            }
        });
        Wedged {
            _listener: listener,
            _held: held_streams,
        }
    }
}

#[cfg(windows)]
mod raw {
    use std::fs::{File, OpenOptions};
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::mpsc;

    use windows_sys::Win32::Foundation::{
        ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn create_sync_pipe(pipe: &str) -> File {
        let name = wide(pipe);
        // SAFETY: `name` is NUL-terminated UTF-16.
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                null(),
            )
        };
        assert_ne!(
            handle,
            INVALID_HANDLE_VALUE,
            "CreateNamedPipeW: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `handle` is an owned valid Windows handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        File::from(owned)
    }

    fn connect_sync_pipe(file: &File) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: `file` is a valid synchronous server pipe handle.
        let ok = unsafe { ConnectNamedPipe(file.as_raw_handle(), null_mut()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            assert_eq!(err, ERROR_PIPE_CONNECTED, "ConnectNamedPipe error {err}");
        }
    }

    pub struct RawClient(File);

    impl RawClient {
        pub fn connect(path: &Path) -> Self {
            let pipe = dit_ipc::pipe_name(path);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pipe)
                .unwrap();
            RawClient(file)
        }

        pub fn exchange_line(&mut self, request: &str) -> String {
            writeln!(self.0, "{request}").unwrap();
            let mut answer = String::new();
            BufReader::new(&self.0).read_line(&mut answer).unwrap();
            answer
        }
    }

    pub fn spawn_single_reply(path: &Path, reply: &'static str) -> std::thread::JoinHandle<()> {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pipe = dit_ipc::pipe_name(path);
        let server = create_sync_pipe(&pipe);
        std::thread::spawn(move || {
            connect_sync_pipe(&server);
            let mut line = String::new();
            BufReader::new(&server).read_line(&mut line).unwrap();
            let mut writer = server;
            writeln!(writer, "{reply}").unwrap();
        })
    }

    /// Holds connected named-pipe instances open without ever replying, simulating a wedged app.
    pub struct Wedged {
        _held: mpsc::Receiver<File>,
    }

    pub fn wedged(path: &Path) -> Wedged {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pipe = dit_ipc::pipe_name(path);
        // Pre-create two listening instances (one for `ping`, one for `show_panel`) so both
        // clients connect immediately and then block on read until `op_timeout` fires.
        let (tx, rx) = mpsc::channel();
        let mut initial = Vec::new();
        for _ in 0..2 {
            initial.push(create_sync_pipe(&pipe));
        }
        std::thread::spawn(move || {
            for instance in initial {
                connect_sync_pipe(&instance);
                if tx.send(instance).is_err() {
                    return;
                }
            }
        });
        Wedged { _held: rx }
    }
}

#[test]
fn a_command_round_trips_with_its_stderr_streamed_before_it_ends() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let (_serving, _echo, release) = serve(&path);

    let mut client = Client::connect(&path).unwrap().expect("a server listens");
    let mut stderr = Tell {
        collected: Vec::new(),
        first: Some(release),
    };
    let done = client
        .run(run(&["commit", "-m", "x y", "--json"]), &mut stderr)
        .unwrap();

    assert_eq!(
        String::from_utf8(stderr.collected).unwrap(),
        "first\nsecond\n"
    );
    assert_eq!(
        done.code, 3,
        "the first stderr line reached the client before the command ended"
    );
    assert_eq!(done.refusal.as_deref(), Some("nope"));
    assert_eq!(
        done.stdout,
        "/some/project Some(\"ada\") Some(\"studio\") commit -m x y --json\n"
    );
}

#[test]
fn one_connection_runs_command_after_command() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let (_serving, _echo, release) = serve(&path);
    drop(release);

    let mut client = Client::connect(&path).unwrap().unwrap();
    for argv in [&["status"][..], &["log"]] {
        let done = client.run(run(argv), &mut io::sink()).unwrap();
        assert!(done.stdout.ends_with(&format!("{}\n", argv[0])));
    }
    client.ping().unwrap();
}

#[test]
fn a_request_of_another_version_is_refused_and_never_run() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let (_serving, _echo, release) = serve(&path);
    drop(release);

    let mut stream = raw::RawClient::connect(&path);
    let answer = stream.exchange_line(&format!(
        r#"{{"v":{},"id":4,"cwd":"/","env":{{}},"argv":["status"]}}"#,
        VERSION + 1
    ));
    let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();

    assert_eq!(answer["id"], 4);
    let message = answer["error"].as_str().unwrap();
    assert!(message.contains("protocol"), "{message}");
    assert!(answer.get("done").is_none());
}

#[test]
fn a_client_told_the_version_is_wrong_fails_instead_of_running_locally() {
    let dir = short_dir();
    let path = dir.path().join("old.sock");
    let old_app = raw::spawn_single_reply(
        &path,
        r#"{"id":1,"error":"The dit app speaks protocol 0."}"#,
    );

    let mut client = Client::connect(&path).unwrap().unwrap();
    let error = client.run(run(&["status"]), &mut io::sink()).unwrap_err();
    old_app.join().unwrap();

    assert!(
        matches!(&error, IpcError::Refused(message) if message == "The dit app speaks protocol 0."),
        "{error:?}"
    );
}

#[test]
fn a_second_instance_asks_the_first_to_show_its_panel() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let (_serving, echo, release) = serve(&path);
    drop(release);

    assert!(
        Server::claim(&path).unwrap().is_none(),
        "the lock is held, so the second instance does not get the socket"
    );
    Client::connect(&path)
        .unwrap()
        .unwrap()
        .show_panel()
        .unwrap();

    assert_eq!(echo.panels.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn a_stale_socket_is_replaced_by_the_instance_that_wins_the_lock() {
    use std::os::unix::net::UnixListener;

    let dir = short_dir();
    let path = socket_in(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // A crashed app leaves its socket file and no listener.
    drop(UnixListener::bind(&path).unwrap());
    assert!(path.exists());
    assert!(
        Client::connect(&path).unwrap().is_none(),
        "a socket nobody listens on is nothing listening"
    );

    let (_serving, _echo, release) = serve(&path);
    drop(release);

    Client::connect(&path)
        .unwrap()
        .expect("the new instance answers")
        .ping()
        .unwrap();
}

#[test]
fn the_endpoint_is_private_and_goes_when_the_server_stops() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let (serving, _echo, release) = serve(&path);
    drop(release);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<std::collections::BTreeSet<_>>(),
            ["dit.sock", "dit.sock.lock"].map(String::from).into(),
            "no staging folder is left beside the socket"
        );
    }

    Client::connect(&path)
        .unwrap()
        .expect("server is listening")
        .ping()
        .unwrap();

    drop(serving);

    #[cfg(unix)]
    assert!(!path.exists());
    assert!(Client::connect(&path).unwrap().is_none());
    assert!(
        Server::claim(&path).unwrap().is_some(),
        "the lock is free again"
    );
}

#[test]
fn nothing_listening_is_none_whether_the_socket_exists_or_not() {
    let dir = short_dir();
    assert!(
        Client::connect(&dir.path().join("none.sock"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn the_default_socket_sits_beside_the_user_config() {
    let path = dit_ipc::default_path().expect("this platform has a config folder");
    assert!(path.ends_with("dit/dit.sock"), "{}", path.display());
}

fn timed_out(error: IpcError) -> bool {
    matches!(error, IpcError::Io { ref source, .. } if source.kind() == io::ErrorKind::TimedOut)
}

#[test]
fn a_ping_or_a_show_panel_to_an_app_that_never_answers_times_out() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let _wedged = raw::wedged(&path);

    for ask in [Client::ping, Client::show_panel] {
        let mut client = Client::connect(&path)
            .unwrap()
            .unwrap()
            .with_op_timeout(Duration::from_millis(300));

        let error = ask(&mut client).unwrap_err();

        assert!(timed_out(error), "an answer that never comes is a timeout");
    }
}

#[test]
fn an_app_that_answers_is_reached_within_the_timeout_and_a_command_is_not_held_to_it() {
    let dir = short_dir();
    let path = socket_in(&dir);
    let (_serving, echo, release) = serve(&path);
    let mut client = Client::connect(&path)
        .unwrap()
        .unwrap()
        .with_op_timeout(Duration::from_millis(200));

    client.ping().unwrap();
    client.show_panel().unwrap();
    assert_eq!(echo.panels.load(Ordering::SeqCst), 1);

    // The command's second line waits three times as long as an operation may.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        let _ = release.send(());
    });
    let done = client
        .run(run(&["status"]), &mut io::sink())
        .expect("a command may take longer than an operation");
    assert_eq!(done.code, 3);
}

#[test]
fn isolated_servers_on_distinct_paths_do_not_collide() {
    let dir_a = short_dir();
    let dir_b = short_dir();
    let path_a = socket_in(&dir_a);
    let path_b = socket_in(&dir_b);

    #[cfg(windows)]
    assert_ne!(dit_ipc::pipe_name(&path_a), dit_ipc::pipe_name(&path_b));

    let (_serving_a, echo_a, release_a) = serve(&path_a);
    let (_serving_b, echo_b, release_b) = serve(&path_b);
    drop(release_a);
    drop(release_b);

    let mut client_a = Client::connect(&path_a).unwrap().unwrap();
    let mut client_b = Client::connect(&path_b).unwrap().unwrap();

    client_a.show_panel().unwrap();
    assert_eq!(echo_a.panels.load(Ordering::SeqCst), 1);
    assert_eq!(echo_b.panels.load(Ordering::SeqCst), 0);

    client_b.show_panel().unwrap();
    client_b.show_panel().unwrap();
    assert_eq!(echo_a.panels.load(Ordering::SeqCst), 1);
    assert_eq!(echo_b.panels.load(Ordering::SeqCst), 2);
}
