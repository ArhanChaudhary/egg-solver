//! Ctrl-C while a list is searched: the search stops, and what was found is
//! printed.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by Ctrl-C while a list is searched (`catch_interrupt`): the searches
/// stop and the lists so far are printed (`Options::cancel`).
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// The SIGINT handler of a list: the first Ctrl-C sets `INTERRUPTED`, a
/// second one ends the process at once. (Only an atomic and `_exit`: both
/// are safe in a signal handler.)
#[cfg(unix)]
extern "C" fn interrupt(_signal: libc::c_int) {
    if INTERRUPTED.swap(true, Ordering::SeqCst) {
        // SAFETY: `_exit` is async-signal-safe and does not return.
        unsafe { libc::_exit(130) };
    }
}

/// From now on Ctrl-C stops the list being searched instead of killing the
/// process (`interrupt`). Only lists do this: a solve for one solution
/// keeps the default handling. (Elsewhere than on Unix: nothing.)
pub fn catch_interrupt() {
    #[cfg(unix)]
    {
        let handler = interrupt as extern "C" fn(libc::c_int);
        // SAFETY: the handler is async-signal-safe (see `interrupt`).
        unsafe { libc::signal(libc::SIGINT, handler as libc::sighandler_t) };
    }
}

/// Undo `catch_interrupt`, and forget a Ctrl-C.
pub fn release_interrupt() {
    #[cfg(unix)]
    // SAFETY: the default handling.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    INTERRUPTED.store(false, Ordering::SeqCst);
}

/// The exit status after the output: 130 if Ctrl-C ended a list (as a process
/// killed by SIGINT reports), else 1 if a solution was wrong, else 0.
pub fn final_status(bad: bool) -> ExitCode {
    if INTERRUPTED.load(Ordering::SeqCst) {
        ExitCode::from(130)
    } else if bad {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
