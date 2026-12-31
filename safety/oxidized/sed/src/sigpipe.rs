//! Ends this program without a word when nobody reads its output any more, as in `... | head -1`, like programs in C.
//! The ports of grep, sed, awk, tar, gzip and xz have the same copy of this file.
//!
//! Rust ignores the signal for that before `main()` starts, and does not tell what was set before. A service manager may have
//! ignored it on purpose: then a failed write is an error with a message.

use std::sync::atomic::{AtomicBool, Ordering};

static WAS_IGNORED: AtomicBool = AtomicBool::new(false);

extern "C" fn look() {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    let known = unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut action) } == 0;
    WAS_IGNORED.store(
        known && action.sa_sigaction == libc::SIG_IGN,
        Ordering::Relaxed,
    );
}

/// Runs before Rust's own start.
#[used]
#[unsafe(link_section = ".init_array")]
static LOOK: extern "C" fn() = look;

pub fn restore() {
    if !WAS_IGNORED.load(Ordering::Relaxed) {
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
}
