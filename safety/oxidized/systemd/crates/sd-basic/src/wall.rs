//! Messages to all terminals that somebody is logged in on.

use crate::hostname_setup::gethostname_malloc;
use crate::io_util::loop_write_full;
use crate::path_util::path_startswith;
use crate::sd_login::{sd_get_sessions, sd_session_get_remote_host, sd_session_get_tty};
use crate::terminal_util::{getttyname_harder, isatty_safe};
use crate::time::{USEC_PER_MSEC, format_timestamp, now};
use crate::user_util::getlogname_malloc;
use crate::{Errno, Result};
use nix::fcntl::OFlag;
use std::ffi::c_char;
use std::os::fd::AsFd;

/// Decides by path, and whether the login is a local one.
pub type MatchTty<'a> = &'a mut dyn FnMut(&str, bool) -> bool;

/// Never blocks for long, whatever the state of the terminal.
fn write_to_terminal(tty: &str, message: &str) -> Result {
    const TIMEOUT: u64 = 50 * USEC_PER_MSEC;
    let flags = OFlag::O_WRONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let fd = nix::fcntl::open(tty, flags, nix::sys::stat::Mode::empty())?;
    if !isatty_safe(fd.as_fd()) {
        return Err(Errno::ENOTTY);
    }
    loop_write_full(fd.as_fd(), message.as_bytes(), TIMEOUT)
}

/// The terminals of all logins, and whether these are local. `ENOPROTOOPT` without a utmp file.
fn utmp_terminals() -> Result<Vec<(String, bool)>> {
    // libc does not tell whether it found the file.
    match nix::unistd::access("/var/run/utmp", nix::unistd::AccessFlags::F_OK) {
        Err(Errno::ENOENT) => return Err(Errno::ENOPROTOOPT),
        r => r?,
    }
    let text = |field: &[c_char]| {
        let bytes: Vec<u8> = field
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let mut terminals = Vec::new();
    // SAFETY: nothing else in this process uses the state that this family of functions shares.
    unsafe { libc::setutxent() };
    loop {
        // SAFETY: as above.
        let entry = unsafe { libc::getutxent() };
        // SAFETY: null at the end, and else a static buffer that stays as it is until the next call.
        let Some(u) = (unsafe { entry.as_ref() }) else {
            break;
        };
        if u.ut_type != libc::USER_PROCESS || u.ut_user[0] == 0 {
            continue;
        }
        let line = text(&u.ut_line);
        let path = if path_startswith(&line, "/dev/").is_some() {
            line
        } else {
            format!("/dev/{line}")
        };
        // Only remote logins have an address.
        terminals.push((path, u.ut_addr_v6 == [0; 4]));
    }
    // SAFETY: as above.
    unsafe { libc::endutxent() };
    Ok(terminals)
}

/// The same as known to logind, and the first error on the way.
fn logind_terminals() -> Result<(Vec<(String, bool)>, Result)> {
    let mut terminals = Vec::new();
    for s in sd_get_sessions()? {
        match sd_session_get_tty(Some(&s)) {
            Ok(tty) => terminals.push((
                format!("/dev/{tty}"),
                sd_session_get_remote_host(Some(&s)).is_err(),
            )),
            Err(Errno::ENXIO | Errno::ENODATA) => {}
            Err(e) => return Ok((terminals, Err(e))),
        }
    }
    Ok((terminals, Ok(())))
}

/// Writes to all terminals that `match_tty` picks, all without it. Goes on after errors, and returns
/// the first one. User and terminal of the sender are determined if not given.
pub fn wall(
    message: &str,
    username: Option<&str>,
    origin_tty: Option<&str>,
    match_tty: Option<MatchTty<'_>>,
) -> Result {
    let username = username.map_or_else(getlogname_malloc, Into::into);
    let origin_tty = origin_tty
        .map(Into::into)
        .or_else(|| getttyname_harder(std::io::stdin().as_fd()).ok());
    let on = origin_tty.map_or_else(String::new, |tty| format!(" on {tty}"));
    let text = format!(
        "\r\nBroadcast message from {username}@{}{on} ({}):\r\n\r\n{message}\r\n\r\n",
        gethostname_malloc(),
        format_timestamp(now(libc::CLOCK_REALTIME)).unwrap_or_default(),
    );
    let (terminals, mut result) = match utmp_terminals() {
        Err(Errno::ENOPROTOOPT) => logind_terminals()?,
        r => (r?, Ok(())),
    };
    let mut match_tty = match_tty;
    for (tty, is_local) in terminals {
        if match_tty.as_mut().is_none_or(|f| f(&tty, is_local)) {
            result = result.and(write_to_terminal(&tty, &text));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_login_is_asked_about() {
        let mut seen = Vec::new();
        let r = wall(
            "not sent to anybody",
            Some("test"),
            None,
            Some(&mut |tty: &str, _| {
                seen.push(tty.to_string());
                false
            }),
        );
        // Without logind either there are no sessions to list.
        assert!(matches!(r, Ok(()) | Err(Errno::ENOENT)), "{r:?}");
        assert!(seen.iter().all(|tty| tty.starts_with("/dev/")));
    }

    #[test]
    fn only_terminals_are_written_to() {
        assert_eq!(write_to_terminal("/dev/null", "x"), Err(Errno::ENOTTY));
        assert_eq!(
            write_to_terminal("/dev/does-not-exist", "x"),
            Err(Errno::ENOENT)
        );
    }
}
