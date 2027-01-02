//! Ctrl-C in a session with a person: it stops the statement that is running,
//! and not the shell with its open transaction. Where nothing is running it
//! ends the shell, as it does in any other program, and so does a second one
//! that comes before the statement has stopped.
//!
//! A script has nobody to go on after its statement is stopped, so there
//! Ctrl-C ends the shell, always: [`listen`] is only called in a session.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};

use ferrous_db::InterruptHandle;

/// Whether the shell is running what it was given, and not waiting for more.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Whether what is running was asked to stop.
static ASKED: AtomicBool = AtomicBool::new(false);
static HANDLE: OnceLock<InterruptHandle> = OnceLock::new();

/// Makes Ctrl-C stop the statements of `handle` from now on.
pub fn listen(handle: InterruptHandle) {
    if HANDLE.set(handle).is_ok() {
        system::listen();
    }
}

/// Runs what the shell was given, in which Ctrl-C does not end the shell.
pub fn while_running<T>(run: impl FnOnce() -> T) -> T {
    ASKED.store(false, Ordering::SeqCst);
    RUNNING.store(HANDLE.get().is_some(), Ordering::SeqCst);
    let done = run();
    RUNNING.store(false, Ordering::SeqCst);
    done
}

/// Whether what is running was asked to stop, and what is left of it is not to
/// be run.
pub fn was_asked() -> bool {
    ASKED.load(Ordering::SeqCst)
}

/// Stops what is running, if anything is. It is called where a signal is
/// handled, so it only writes to what is atomic.
fn ask() -> bool {
    let Some(handle) = HANDLE.get() else {
        return false;
    };
    if !RUNNING.swap(false, Ordering::SeqCst) {
        return false;
    }
    ASKED.store(true, Ordering::SeqCst);
    handle.interrupt();
    true
}

#[cfg(unix)]
mod system {
    use std::ffi::c_int;

    const SIGINT: c_int = 2;
    const SIG_DFL: usize = 0;

    extern "C" {
        fn signal(signal: c_int, handler: usize) -> usize;
        fn raise(signal: c_int) -> c_int;
    }

    extern "C" fn on_signal(_: c_int) {
        if !super::ask() {
            // What the system does with it otherwise, so that who started the
            // shell sees how it ended.
            // SAFETY: both may be called where a signal is handled.
            unsafe {
                signal(SIGINT, SIG_DFL);
                raise(SIGINT);
            }
        }
    }

    pub(super) fn listen() {
        let handler: extern "C" fn(c_int) = on_signal;
        // SAFETY: `handler` is a function of the type that the system calls,
        // and it does only what may be done where a signal is handled.
        unsafe { signal(SIGINT, handler as usize) };
    }
}

#[cfg(windows)]
mod system {
    type Handler = extern "system" fn(u32) -> i32;

    const CTRL_C_EVENT: u32 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }

    /// Whether it was handled. What is not ends the program.
    extern "system" fn on_event(event: u32) -> i32 {
        i32::from(event == CTRL_C_EVENT && super::ask())
    }

    pub(super) fn listen() {
        // SAFETY: `on_event` is a function of the type that the system calls,
        // in a thread of its own.
        unsafe { SetConsoleCtrlHandler(Some(on_event), 1) };
    }
}

#[cfg(not(any(unix, windows)))]
mod system {
    pub(super) fn listen() {}
}
