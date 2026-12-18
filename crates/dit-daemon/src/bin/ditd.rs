//! `ditd`: headless dit DAW version-control daemon.
//!
//! Runs the generic `dit-daemon` core with [`dit_daemon::NoopHooks`]: watches configured projects,
//! runs launch catch-up, records saves, time segments, and checkpoints, optionally runs the push
//! queue, and listens on the local IPC socket — with no window, tray bar, or host extensions.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use clap::Parser;
use dit_daemon::headless::{self, Cli};

static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
fn install_signal_handlers() {
    extern "C" fn handle_signal(_sig: libc::c_int) {
        SIGNAL_STOP.store(true, Ordering::SeqCst);
    }
    // SAFETY: `handle_signal` only performs an async-signal-safe atomic store.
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
}

#[cfg(windows)]
fn install_signal_handlers() {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn handle_ctrl(ctrl_type: u32) -> i32 {
        if matches!(
            ctrl_type,
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT
        ) {
            SIGNAL_STOP.store(true, Ordering::SeqCst);
            1
        } else {
            0
        }
    }

    // SAFETY: `handle_ctrl` follows the Windows console control handler ABI and only sets an atomic.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handle_ctrl), 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn install_signal_handlers() {}

fn main() -> ExitCode {
    let cli = Cli::parse();
    install_signal_handlers();

    let shutdown = Arc::new(AtomicBool::new(false));
    let bridge_stop = Arc::new(AtomicBool::new(false));
    let bridge = {
        let shutdown = shutdown.clone();
        let bridge_stop = bridge_stop.clone();
        thread::spawn(move || {
            while !bridge_stop.load(Ordering::SeqCst) {
                if SIGNAL_STOP.load(Ordering::SeqCst) {
                    shutdown.store(true, Ordering::SeqCst);
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
    };

    let result = headless::run(cli, shutdown);
    bridge_stop.store(true, Ordering::SeqCst);
    let _ = bridge.join();

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ditd: {error}");
            ExitCode::FAILURE
        }
    }
}
