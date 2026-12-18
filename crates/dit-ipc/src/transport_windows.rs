//! Windows named-pipe transport for `dit-ipc`.
//!
//! Each socket path (for example `%APPDATA%\dit\dit.sock` or a per-test temp path) hashes to a
//! deterministic pipe address under `\\.\pipe\dit-<hash>`, so concurrent tests using distinct
//! directories never collide. Server pipe instances carry a protected DACL restricting access to
//! the current user and Local System, and reject remote clients (`PIPE_REJECT_REMOTE_CLIENTS`).
//!
//! Both server and client handles open with `FILE_FLAG_OVERLAPPED` so concurrent reads and writes
//! never block each other, operation timeouts cancel cleanly via `CancelIoEx`, and server shutdown
//! wakes the accept loop immediately through a manual-reset event.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT,
    GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, ResetEvent, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};

use crate::IpcError;
use crate::server::Handler;

/// Kernel buffer size per named-pipe direction.
const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

/// How long `Client::connect` waits on `ERROR_PIPE_BUSY` while the server creates the next
/// listening instance.
const BUSY_WAIT_MS: u32 = 1_000;

/// Maps a socket path to a deterministic, isolated Windows named-pipe address (`\\.\pipe\dit-…`).
///
/// Canonicalizing an existing parent directory normalizes drive casing, 8.3 short paths, relative
/// segments and separators so server and client always derive the same pipe name.
pub fn pipe_name(path: &Path) -> String {
    let normalized = normalize_path(path);
    let digest = Sha256::digest(normalized.as_bytes());
    let mut name = String::from(r"\\.\pipe\dit-");
    for byte in &digest[..16] {
        let _ = write!(&mut name, "{byte:02x}");
    }
    name
}

fn normalize_path(path: &Path) -> String {
    let resolved = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => match parent.canonicalize() {
            Ok(canonical_parent) => canonical_parent.join(name),
            Err(_) => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        },
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
    };
    let text = resolved.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    stripped.replace('/', r"\").to_lowercase()
}

fn encode_wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Owned Windows kernel `HANDLE`, closed on drop.
struct OwnedHandle(HANDLE);

// SAFETY: Named-pipe and event handles are kernel objects safe to move and share across threads;
// concurrent overlapped reads and writes on the same handle use independent `OVERLAPPED` structs
// and event handles.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned valid Windows handle.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn create_event() -> io::Result<OwnedHandle> {
    // SAFETY: unnamed manual-reset event, initially nonsignaled.
    let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedHandle(handle))
    }
}

/// Self-relative Windows security descriptor allocated via SDDL, freed with `LocalFree`.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: A self-relative security descriptor is an immutable heap allocation safe to send to
// the accept thread.
unsafe impl Send for SecurityDescriptor {}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe { LocalFree(self.0) };
        }
    }
}

fn current_user_sid_string() -> io::Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: opens the current process's access token for querying user SID.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(token);

    let mut needed: u32 = 0;
    // SAFETY: probing required buffer size for `TokenUser`.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }

    let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
    let mut buf = vec![0usize; words];
    // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `GetTokenInformation(TokenUser)` populated `TOKEN_USER` at the start of `buf`.
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_ptr: *mut u16 = null_mut();
    // SAFETY: `user.User.Sid` points into `buf`, which stays live through this call.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) } == 0 {
        return Err(io::Error::last_os_error());
    }

    struct LocalWide(*mut u16);
    impl Drop for LocalWide {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: allocated by `ConvertSidToStringSidW`.
                unsafe { LocalFree(self.0.cast()) };
            }
        }
    }
    let _guard = LocalWide(sid_ptr);

    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
    while unsafe { *sid_ptr.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `sid_ptr` points to `len` valid UTF-16 code units.
    let slice = unsafe { std::slice::from_raw_parts(sid_ptr, len) };
    Ok(String::from_utf16_lossy(slice))
}

fn current_user_security_descriptor() -> io::Result<SecurityDescriptor> {
    let sid = current_user_sid_string()?;
    // Protected DACL granting full access only to the current user and Local System.
    let sddl = encode_wide(&format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"));
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `sddl` is NUL-terminated UTF-16; `sd` receives a `LocalAlloc`'d self-relative SD.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(SecurityDescriptor(sd))
}

fn create_pipe_instance(
    pipe_wide: &[u16],
    sd: &SecurityDescriptor,
    first: bool,
) -> io::Result<OwnedHandle> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `pipe_wide` is NUL-terminated UTF-16; `sa` borrows `sd` for the duration of the call.
    let handle = unsafe {
        CreateNamedPipeW(
            pipe_wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            &sa,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedHandle(handle))
    }
}

/// Bidirectional byte stream over an overlapped Windows named-pipe handle.
pub(crate) struct Stream {
    handle: Arc<OwnedHandle>,
    read_event: OwnedHandle,
    write_event: OwnedHandle,
    timeout: Arc<Mutex<Option<Duration>>>,
}

impl Stream {
    fn from_handle(handle: OwnedHandle) -> io::Result<Self> {
        Ok(Stream {
            handle: Arc::new(handle),
            read_event: create_event()?,
            write_event: create_event()?,
            timeout: Arc::new(Mutex::new(None)),
        })
    }

    /// Connects to the named pipe derived from `path`, returning `Ok(None)` when no server listens.
    pub(crate) fn connect(path: &Path) -> Result<Option<Self>, IpcError> {
        let pipe_wide = encode_wide(&pipe_name(path));
        loop {
            // SAFETY: `pipe_wide` is NUL-terminated UTF-16.
            let handle = unsafe {
                CreateFileW(
                    pipe_wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                let stream = Stream::from_handle(OwnedHandle(handle))
                    .map_err(|e| IpcError::io("connect to the dit app", e))?;
                return Ok(Some(stream));
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error().map(|code| code as u32) {
                Some(ERROR_FILE_NOT_FOUND) => return Ok(None),
                Some(ERROR_PIPE_BUSY) => {
                    // Wait for the server's accept loop to create the next listening instance.
                    // SAFETY: `pipe_wide` is NUL-terminated UTF-16.
                    let waited = unsafe { WaitNamedPipeW(pipe_wide.as_ptr(), BUSY_WAIT_MS) };
                    if waited == 0 {
                        let wait_err = io::Error::last_os_error();
                        match wait_err.raw_os_error().map(|code| code as u32) {
                            Some(ERROR_FILE_NOT_FOUND) => return Ok(None),
                            Some(ERROR_SEM_TIMEOUT) => {
                                return Err(IpcError::io(
                                    format!("connect to the dit app at {}", path.display()),
                                    io::Error::new(io::ErrorKind::TimedOut, wait_err),
                                ));
                            }
                            _ => {
                                return Err(IpcError::io(
                                    format!("connect to the dit app at {}", path.display()),
                                    wait_err,
                                ));
                            }
                        }
                    }
                }
                _ => {
                    return Err(IpcError::io(
                        format!("connect to the dit app at {}", path.display()),
                        err,
                    ));
                }
            }
        }
    }

    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Stream {
            handle: self.handle.clone(),
            read_event: create_event()?,
            write_event: create_event()?,
            timeout: self.timeout.clone(),
        })
    }

    pub(crate) fn set_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        *self.timeout.lock().unwrap_or_else(|e| e.into_inner()) = timeout;
        Ok(())
    }

    fn timeout_ms(&self) -> u32 {
        match *self.timeout.lock().unwrap_or_else(|e| e.into_inner()) {
            None => INFINITE,
            Some(duration) if duration.is_zero() => 0,
            Some(duration) => u32::try_from(duration.as_millis())
                .unwrap_or(u32::MAX - 1)
                .max(1),
        }
    }
}

/// Waits for an in-flight overlapped operation on `handle`, cancelling and draining it before
/// returning if the timeout expires so neither `overlapped` nor the I/O buffer is left in use by
/// the kernel.
fn wait_overlapped(
    handle: HANDLE,
    event: HANDLE,
    overlapped: &mut OVERLAPPED,
    timeout_ms: u32,
) -> Result<usize, u32> {
    // SAFETY: `event` is a valid manual-reset event associated with `overlapped`.
    let wait = unsafe { WaitForSingleObject(event, timeout_ms) };
    let mut transferred: u32 = 0;
    if wait == WAIT_OBJECT_0 {
        // SAFETY: the I/O signaled completion; `overlapped` is still pinned on the caller's stack.
        if unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, 0) } != 0 {
            return Ok(transferred as usize);
        }
        // SAFETY: reads the thread-local Win32 error code from `GetOverlappedResult`.
        return Err(unsafe { GetLastError() });
    }

    // Cancel the pending I/O and block until the kernel acknowledges completion or cancellation,
    // ensuring `overlapped` and the caller's buffer are no longer touched after we return.
    // SAFETY: `handle` and `overlapped` remain valid until `GetOverlappedResult(..., TRUE)` returns.
    unsafe {
        CancelIoEx(handle, overlapped);
    }
    if unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, 1) } != 0 {
        return Ok(transferred as usize);
    }
    if wait == WAIT_TIMEOUT {
        Err(ERROR_SEM_TIMEOUT)
    } else {
        // SAFETY: reads the thread-local Win32 error code.
        Err(unsafe { GetLastError() })
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `self.read_event` is an owned valid event handle.
        if unsafe { ResetEvent(self.read_event.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `OVERLAPPED` is a plain Win32 POD struct.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.read_event.0;
        let mut read: u32 = 0;

        // SAFETY: `buf` and `overlapped` stay live until synchronous completion or
        // `wait_overlapped` finishes `GetOverlappedResult`.
        let ok = unsafe {
            ReadFile(
                self.handle.0,
                buf.as_mut_ptr(),
                len,
                &mut read,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(read as usize);
        }
        // SAFETY: reads the thread-local Win32 error code from `ReadFile`.
        let err = unsafe { GetLastError() };
        let code = match err {
            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => return Ok(0),
            ERROR_IO_PENDING => match wait_overlapped(
                self.handle.0,
                self.read_event.0,
                &mut overlapped,
                self.timeout_ms(),
            ) {
                Ok(n) => return Ok(n),
                Err(code) => code,
            },
            other => other,
        };
        match code {
            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Ok(0),
            ERROR_SEM_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe read timed out",
            )),
            other => Err(io::Error::from_raw_os_error(other as i32)),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `self.write_event` is an owned valid event handle.
        if unsafe { ResetEvent(self.write_event.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `OVERLAPPED` is a plain Win32 POD struct.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.write_event.0;
        let mut written: u32 = 0;

        // SAFETY: `buf` and `overlapped` stay live until synchronous completion or
        // `wait_overlapped` finishes `GetOverlappedResult`.
        let ok = unsafe {
            WriteFile(
                self.handle.0,
                buf.as_ptr(),
                len,
                &mut written,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(written as usize);
        }
        // SAFETY: reads the thread-local Win32 error code from `WriteFile`.
        let err = unsafe { GetLastError() };
        let code = match err {
            ERROR_IO_PENDING => match wait_overlapped(
                self.handle.0,
                self.write_event.0,
                &mut overlapped,
                self.timeout_ms(),
            ) {
                Ok(n) => return Ok(n),
                Err(code) => code,
            },
            other => other,
        };
        match code {
            ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
            ERROR_SEM_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe write timed out",
            )),
            other => Err(io::Error::from_raw_os_error(other as i32)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        // `WriteFile` writes directly into the kernel pipe buffer; `FlushFileBuffers` would block
        // until the remote peer reads everything, which would deadlock against a wedged peer.
        Ok(())
    }
}

/// A bound Windows named-pipe listener holding its first listening instance.
pub(crate) struct Listener {
    first_pipe: OwnedHandle,
    pipe_wide: Vec<u16>,
    sd: SecurityDescriptor,
}

impl Listener {
    /// Creates the first listening named-pipe instance for `path` with a current-user DACL.
    pub(crate) fn bind(path: &Path) -> Result<Self, IpcError> {
        let pipe = pipe_name(path);
        let pipe_wide = encode_wide(&pipe);
        let sd = current_user_security_descriptor()
            .map_err(|e| IpcError::io(format!("secure pipe for {}", path.display()), e))?;
        let first_pipe = create_pipe_instance(&pipe_wide, &sd, true)
            .map_err(|e| IpcError::io(format!("bind {pipe}"), e))?;
        Ok(Listener {
            first_pipe,
            pipe_wide,
            sd,
        })
    }

    /// Spawns the accept thread, handing each connected pipe stream to `on_connection`.
    pub(crate) fn serve(
        self,
        handler: Arc<dyn Handler>,
        on_connection: fn(&dyn Handler, Stream),
    ) -> AcceptLoop {
        let stop_event = Arc::new(create_event().expect("create named-pipe stop event"));
        let accepting = {
            let stop_event = stop_event.clone();
            thread::spawn(move || {
                accept(
                    self.first_pipe,
                    &self.pipe_wide,
                    &self.sd,
                    &handler,
                    &stop_event,
                    on_connection,
                );
            })
        };
        AcceptLoop {
            stop_event,
            accepting: Some(accepting),
        }
    }
}

/// Running accept loop; dropping it signals `stop_event`, cancels pending `ConnectNamedPipe`,
/// closes the listening pipe handle, and joins the accept thread.
pub(crate) struct AcceptLoop {
    stop_event: Arc<OwnedHandle>,
    accepting: Option<JoinHandle<()>>,
}

impl Drop for AcceptLoop {
    fn drop(&mut self) {
        // SAFETY: `stop_event` is an owned valid manual-reset event.
        unsafe { SetEvent(self.stop_event.0) };
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
    }
}

fn accept(
    first_pipe: OwnedHandle,
    pipe_wide: &[u16],
    sd: &SecurityDescriptor,
    handler: &Arc<dyn Handler>,
    stop_event: &OwnedHandle,
    on_connection: fn(&dyn Handler, Stream),
) {
    let Ok(connect_event) = create_event() else {
        return;
    };
    let mut current = Some(first_pipe);
    loop {
        let pipe = match current.take() {
            Some(pipe) => pipe,
            None => match create_pipe_instance(pipe_wide, sd, false) {
                Ok(pipe) => pipe,
                Err(_) => {
                    // Check stop before retrying a transient creation failure.
                    // SAFETY: `stop_event` is valid.
                    if unsafe { WaitForSingleObject(stop_event.0, 50) } == WAIT_OBJECT_0 {
                        return;
                    }
                    continue;
                }
            },
        };

        // SAFETY: `connect_event` is valid.
        if unsafe { ResetEvent(connect_event.0) } == 0 {
            return;
        }
        // SAFETY: `OVERLAPPED` is a plain Win32 POD struct.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = connect_event.0;

        // SAFETY: `pipe` and `overlapped` stay live through completion or cancellation below.
        let connected = if unsafe { ConnectNamedPipe(pipe.0, &mut overlapped) } != 0 {
            true
        } else {
            // SAFETY: reads error from `ConnectNamedPipe`.
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => true,
                ERROR_IO_PENDING => {
                    let handles = [stop_event.0, connect_event.0];
                    // SAFETY: both handles are valid for the duration of this wait.
                    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        // Stop signaled: cancel pending connect and drain overlapped result before
                        // `overlapped` leaves the stack.
                        // SAFETY: `pipe` and `overlapped` are valid.
                        unsafe {
                            CancelIoEx(pipe.0, &overlapped);
                            let mut ignored = 0u32;
                            GetOverlappedResult(pipe.0, &overlapped, &mut ignored, 1);
                        }
                        return;
                    }
                    if wait == WAIT_OBJECT_0 + 1 {
                        let mut ignored = 0u32;
                        // SAFETY: `connect_event` signaled completion.
                        unsafe { GetOverlappedResult(pipe.0, &overlapped, &mut ignored, 0) != 0 }
                    } else {
                        // SAFETY: cancel and drain before dropping `overlapped`.
                        unsafe {
                            CancelIoEx(pipe.0, &overlapped);
                            let mut ignored = 0u32;
                            GetOverlappedResult(pipe.0, &overlapped, &mut ignored, 1);
                        }
                        false
                    }
                }
                _ => false,
            }
        };

        // Check whether stop raced with a connection.
        // SAFETY: `stop_event` is valid.
        if unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0 {
            return;
        }

        if connected {
            // Create the next listening instance immediately so another client never sees
            // ERROR_FILE_NOT_FOUND while this connection runs.
            current = create_pipe_instance(pipe_wide, sd, false).ok();
            if let Ok(stream) = Stream::from_handle(pipe) {
                let handler = handler.clone();
                thread::spawn(move || on_connection(&*handler, stream));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_rejects_second_listener_on_existing_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("dit.sock");
        let _first = Listener::bind(&sock).expect("initial bind should succeed");
        let second = Listener::bind(&sock);
        assert!(
            second.is_err(),
            "second Listener::bind on an existing pipe must fail with FILE_FLAG_FIRST_PIPE_INSTANCE"
        );
    }
}
