//! `ditd`: headless dit DAW version-control daemon.
//!
//! Runs the generic `dit-daemon` core with [`dit_daemon::NoopHooks`]: watches configured projects,
//! runs launch catch-up, records saves, time segments, and checkpoints, optionally runs the push
//! queue, and listens on the local IPC socket — with no window, tray bar, or host extensions.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use clap::Parser;
use dit_daemon::headless::{self, Cli, ShutdownHandle};

#[cfg(unix)]
mod signal_wakeup {
    use std::io;
    use std::sync::atomic::{AtomicI32, Ordering};

    static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handle_signal(_sig: libc::c_int) {
        let fd = SIGNAL_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write` is async-signal-safe and `fd` is configured `O_NONBLOCK`.
            unsafe {
                let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
            }
        }
    }

    pub struct SignalWakeup {
        read_fd: libc::c_int,
        write_fd: libc::c_int,
    }

    impl SignalWakeup {
        pub fn install() -> io::Result<Self> {
            let mut fds = [-1 as libc::c_int; 2];
            // SAFETY: `fds` is a valid 2-element array for `pipe`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let (read_fd, write_fd) = (fds[0], fds[1]);
            // SAFETY: Both descriptors are newly created open pipe ends.
            unsafe {
                let _ = libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let _ = libc::fcntl(write_fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let flags = libc::fcntl(write_fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            SIGNAL_WRITE_FD.store(write_fd, Ordering::Release);
            // SAFETY: `handle_signal` only loads an atomic fd and calls async-signal-safe `write`.
            unsafe {
                libc::signal(
                    libc::SIGINT,
                    handle_signal as *const () as libc::sighandler_t,
                );
                libc::signal(
                    libc::SIGTERM,
                    handle_signal as *const () as libc::sighandler_t,
                );
            }
            Ok(SignalWakeup { read_fd, write_fd })
        }

        pub fn wait(&self) {
            let mut buf = [0u8; 16];
            loop {
                // SAFETY: `read_fd` is a valid blocking pipe read end owned by `self`.
                let n = unsafe {
                    libc::read(
                        self.read_fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n >= 0 {
                    return;
                }
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return;
                }
            }
        }

        pub fn wake(&self) {
            let byte: u8 = 0;
            // SAFETY: `write_fd` is a valid non-blocking pipe write end owned by `self`.
            unsafe {
                let _ = libc::write(self.write_fd, (&raw const byte).cast::<libc::c_void>(), 1);
            }
        }
    }

    impl Drop for SignalWakeup {
        fn drop(&mut self) {
            SIGNAL_WRITE_FD.store(-1, Ordering::Release);
            // SAFETY: Resetting signal handlers and closing owned pipe descriptors on exit.
            unsafe {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::close(self.read_fd);
                libc::close(self.write_fd);
            }
        }
    }
}

#[cfg(windows)]
mod signal_wakeup {
    use std::io;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
    };

    static SIGNAL_EVENT: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn handle_ctrl(ctrl_type: u32) -> i32 {
        if matches!(
            ctrl_type,
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT
        ) {
            let raw = SIGNAL_EVENT.load(Ordering::Acquire);
            if raw != 0 {
                // SAFETY: `raw` is a valid manual-reset Win32 event handle while installed.
                unsafe {
                    let _ = SetEvent(raw as HANDLE);
                }
            }
            1
        } else {
            0
        }
    }

    pub struct SignalWakeup {
        handle: HANDLE,
    }

    // SAFETY: Win32 event handles may be waited on and signaled from any thread.
    unsafe impl Send for SignalWakeup {}
    unsafe impl Sync for SignalWakeup {}

    impl SignalWakeup {
        pub fn install() -> io::Result<Self> {
            // SAFETY: Creating an unnamed manual-reset Win32 event initialized to non-signaled.
            let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            SIGNAL_EVENT.store(handle as isize, Ordering::Release);
            // SAFETY: `handle_ctrl` follows the Windows console control handler ABI.
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(handle_ctrl), 1);
            }
            Ok(SignalWakeup { handle })
        }

        pub fn wait(&self) {
            // SAFETY: `self.handle` is a valid Win32 event handle owned by `self`.
            unsafe {
                let _ = WaitForSingleObject(self.handle, INFINITE);
            }
        }

        pub fn wake(&self) {
            // SAFETY: `self.handle` is a valid Win32 event handle owned by `self`.
            unsafe {
                let _ = SetEvent(self.handle);
            }
        }
    }

    impl Drop for SignalWakeup {
        fn drop(&mut self) {
            SIGNAL_EVENT.store(0, Ordering::Release);
            // SAFETY: Unregistering handler and closing owned Win32 event handle on exit.
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(handle_ctrl), 0);
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod signal_wakeup {
    use std::io;
    use std::sync::{Condvar, Mutex};

    pub struct SignalWakeup {
        woken: Mutex<bool>,
        changed: Condvar,
    }

    impl SignalWakeup {
        pub fn install() -> io::Result<Self> {
            Ok(SignalWakeup {
                woken: Mutex::new(false),
                changed: Condvar::new(),
            })
        }

        pub fn wait(&self) {
            let woken = self.woken.lock().unwrap_or_else(|p| p.into_inner());
            let _ = self
                .changed
                .wait_while(woken, |woken| !*woken)
                .unwrap_or_else(|p| p.into_inner());
        }

        pub fn wake(&self) {
            *self.woken.lock().unwrap_or_else(|p| p.into_inner()) = true;
            self.changed.notify_all();
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let wakeup = match signal_wakeup::SignalWakeup::install() {
        Ok(wakeup) => Arc::new(wakeup),
        Err(error) => {
            eprintln!("ditd: failed to install signal handler: {error}");
            return ExitCode::FAILURE;
        }
    };

    let shutdown = ShutdownHandle::new();
    let bridge_stop = Arc::new(AtomicBool::new(false));
    let bridge = {
        let wakeup = wakeup.clone();
        let shutdown = shutdown.clone();
        let bridge_stop = bridge_stop.clone();
        thread::spawn(move || {
            wakeup.wait();
            if !bridge_stop.load(Ordering::SeqCst) {
                shutdown.trigger();
            }
        })
    };

    let result = headless::run_with_shutdown(cli, shutdown);
    bridge_stop.store(true, Ordering::SeqCst);
    wakeup.wake();
    let _ = bridge.join();

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ditd: {error}");
            ExitCode::FAILURE
        }
    }
}
