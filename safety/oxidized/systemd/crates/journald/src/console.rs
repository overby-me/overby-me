//! `src/journal/journald-console.c`

use std::io::IoSlice;
use std::sync::OnceLock;

use nix::fcntl::OFlag;
use nix::sys::uio::writev;
use sd_basic::fileio::read_boolean_file;
use sd_basic::log::log_pri;
use sd_basic::log_debug_errno;
use sd_basic::process_util::pid_get_comm;
use sd_basic::terminal_util::{get_log_colors, open_terminal};
use sd_basic::time::{NSEC_PER_SEC, now_nsec};

use crate::manager::{Manager, cstring};

fn prefix_timestamp() -> bool {
    static CACHED_PRINTK_TIME: OnceLock<bool> = OnceLock::new();
    *CACHED_PRINTK_TIME
        .get_or_init(|| read_boolean_file("/sys/module/printk/parameters/time") == Ok(true))
}

/// `identifier[pid]: ` or what is known of that. Without an identifier the name of the process takes its place.
pub fn header(identifier: Option<&[u8]>, ucred: Option<&libc::ucred>) -> Vec<u8> {
    let mut h = Vec::new();
    match (ucred, identifier) {
        (Some(ucred), _) => {
            match identifier {
                Some(i) => h.extend_from_slice(cstring(i)),
                None => h.extend_from_slice(pid_get_comm(ucred.pid).unwrap_or_default().as_bytes()),
            }
            h.extend_from_slice(format!("[{}]: ", ucred.pid).as_bytes());
        }
        (None, Some(i)) => {
            h.extend_from_slice(cstring(i));
            h.extend_from_slice(b": ");
        }
        (None, None) => {}
    }
    h
}

pub fn manager_forward_console(
    m: &Manager,
    priority: i32,
    identifier: Option<&[u8]>,
    message: &[u8],
    ucred: Option<&libc::ucred>,
) {
    if log_pri(priority) > m.config.max_level_console {
        return;
    }

    let timestamp = if prefix_timestamp() {
        let n = now_nsec(libc::CLOCK_MONOTONIC);
        format!("[{:5}.{:06}] ", n / NSEC_PER_SEC, n % NSEC_PER_SEC / 1000)
    } else {
        String::new()
    };
    let header = header(identifier, ucred);
    let colors = get_log_colors(log_pri(priority));
    let iovec = [
        timestamp.as_bytes(),
        &header,
        colors.on.as_bytes(),
        cstring(message),
        colors.off.as_bytes(),
        b"\n",
    ]
    .map(IoSlice::new);

    // Opened and closed for each line on purpose: the kernel's SAK kills everybody who has the console open, and
    // there is no need to recover from hangups this way.
    let tty = m.config.tty_path.as_deref().unwrap_or("/dev/console");
    let fd = match open_terminal(tty, OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC) {
        Ok(fd) => fd,
        Err(e) => {
            log_debug_errno!(e, "Failed to open {tty} for logging");
            return;
        }
    };
    if let Err(e) = writev(&fd, &iovec) {
        log_debug_errno!(e, "Failed to write to {tty} for logging");
    }
}
