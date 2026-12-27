//! `src/core/show-status.c`: status messages on the console.

use std::io::IoSlice;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};

use bitflags::bitflags;
use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_NORMAL, ANSI_RED, getenv_terminal_is_dumb};
use sd_basic::log::log_get_show_color;
use sd_basic::parse_util::{parse_boolean, safe_atoi};
use sd_basic::string_util::ellipsize;
use sd_basic::terminal_util::{
    ANSI_ERASE_TO_END_OF_LINE, ANSI_REVERSE_LINEFEED, fd_columns, open_terminal,
};
use sd_basic::{Errno, Result};

use crate::manager::ShowStatus;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ShowStatusFlags: u32 {
        const ELLIPSIZE = 1 << 0;
        /// The next message replaces this one.
        const EPHEMERAL = 1 << 1;
    }
}

/// As wide as the brackets with the status in front of a message.
const STATUS_INDENT: &str = "         ";

pub fn show_status_on(s: ShowStatus) -> bool {
    matches!(s, ShowStatus::Temporary | ShowStatus::Yes)
}

/// `show_status_from_string()`, which understands booleans as well.
pub fn show_status_from_string(s: &str) -> Option<ShowStatus> {
    match parse_boolean(s) {
        Ok(true) => Some(ShowStatus::Yes),
        Ok(false) => Some(ShowStatus::No),
        Err(_) => ShowStatus::from_string(s),
    }
}

/// For the configuration, where `temporary` makes no sense.
pub fn parse_show_status(s: &str) -> Result<ShowStatus> {
    show_status_from_string(s)
        .filter(|s| *s != ShowStatus::Temporary)
        .ok_or(Errno::EINVAL)
}

/// One frame of the animation: a light that moves over `width` columns. At 0
/// and `width + 1` its center is behind the corner.
pub fn draw_cylon(width: usize, pos: usize) -> String {
    debug_assert!(
        pos <= width + 1,
        "position {pos} is outside of {width} columns"
    );
    let color = |c: &'static str| if log_get_show_color() { c } else { "" };

    let mut s = String::new();
    if pos > 1 {
        s.push_str(&" ".repeat(pos - 2));
        s.push_str(color(ANSI_RED));
        s.push('*');
    }
    if pos > 0 && pos <= width {
        s.push_str(color(ANSI_HIGHLIGHT_RED));
        s.push('*');
    }
    s.push_str(color(ANSI_NORMAL));
    if pos < width {
        s.push_str(color(ANSI_RED));
        s.push('*');
        s.push_str(&" ".repeat(width - 1 - pos));
        s.push_str(color(ANSI_NORMAL));
    }
    s
}

/// The number of columns, from the terminal, $COLUMNS or by convention.
fn console_columns(fd: std::os::fd::BorrowedFd) -> usize {
    fd_columns(fd)
        .ok()
        .or_else(|| {
            sd_basic::env_util::getenv("COLUMNS").and_then(|e| safe_atoi(&e).ok()?.try_into().ok())
        })
        .filter(|c| *c > 0)
        .unwrap_or(80) as usize
}

/// Prints `[status] message`, or the message indented if the status is empty.
/// This does not depend on the settings of the log.
pub fn status_printf(status: Option<&str>, flags: ShowStatusFlags, message: &str) -> Result {
    static PREV_EPHEMERAL: AtomicBool = AtomicBool::new(false);

    let dumb = getenv_terminal_is_dumb();

    // Not kept open on purpose: with SAK the kernel kills whoever has the
    // console open, PID 1 included. It also saves us from handling hangups.
    let flags_open = OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let fd = open_terminal("/dev/console", flags_open)?;

    let mut message = message.to_owned();
    if flags.contains(ShowStatusFlags::ELLIPSIZE) && !dumb {
        let indent = if status.is_some() {
            STATUS_INDENT.len()
        } else {
            0
        };
        let max = console_columns(fd.as_fd())
            .saturating_sub(indent + 1)
            .max(3);
        message = ellipsize(&message, max, 50).unwrap_or(message);
    }

    let ephemeral = flags.contains(ShowStatusFlags::EPHEMERAL);
    let prev_ephemeral = PREV_EPHEMERAL.load(Ordering::Relaxed);

    let mut parts: Vec<&str> = Vec::with_capacity(9);
    if prev_ephemeral && !dumb {
        parts.extend([ANSI_REVERSE_LINEFEED, "\r", ANSI_ERASE_TO_END_OF_LINE]);
    }
    match status {
        Some("") => parts.push(STATUS_INDENT),
        Some(status) => parts.extend(["[", status, "] "]),
        None => {}
    }
    parts.push(&message);
    // The terminal may be in raw mode. A dumb one might take CRNL for two lines.
    parts.push(if dumb { "\n" } else { "\r\n" });
    if prev_ephemeral && !ephemeral && !dumb {
        parts.push(ANSI_ERASE_TO_END_OF_LINE);
    }
    PREV_EPHEMERAL.store(ephemeral, Ordering::Relaxed);

    let iov: Vec<_> = parts.iter().map(|p| IoSlice::new(p.as_bytes())).collect();
    nix::sys::uio::writev(&fd, &iov).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    // As upstream's test-cylon.c, which only prints them.
    #[test]
    fn cylon_has_the_same_width_in_all_positions() {
        sd_basic::log::log_show_color(false);
        let frames: Vec<_> = (0..=7).map(|pos| draw_cylon(6, pos)).collect();
        assert_eq!(
            frames,
            [
                "*     ", "**    ", "***   ", " ***  ", "  *** ", "   ***", "    **", "     *"
            ]
        );
    }

    #[test]
    fn status_can_be_a_boolean() {
        assert_eq!(parse_show_status("yes"), Ok(ShowStatus::Yes));
        assert_eq!(parse_show_status("0"), Ok(ShowStatus::No));
        assert_eq!(parse_show_status("auto"), Ok(ShowStatus::Auto));
        assert_eq!(parse_show_status("error"), Ok(ShowStatus::Error));
        assert_eq!(parse_show_status("temporary"), Err(Errno::EINVAL));
        assert_eq!(parse_show_status("maybe"), Err(Errno::EINVAL));
    }
}
