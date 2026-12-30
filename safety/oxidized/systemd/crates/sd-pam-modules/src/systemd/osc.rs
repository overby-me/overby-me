//! The OSC sequences around a session on a terminal.

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::OFlag;
use sd_basic::fd_util::{fd_move_above_stdio, fd_reopen};
use sd_basic::id128::Id128;
use sd_basic::io_util::loop_write;
use sd_basic::log::LOG_ERR;
use sd_basic::osc_context::{osc_context_close, osc_context_open_session};
use sd_basic::terminal_util::isatty_safe;
use sd_userdb::UserRecord;

use crate::systemd::{PamResult, Session};

const CONTEXT_ID: &str = "systemd.osc-context-id";
const CONTEXT_FD: &str = "systemd.osc-context-fd";

/// Written to stdout directly, after making sure that it is a terminal: messages of PAM end with a newline.
pub fn open_osc_context(s: &Session, session_type: Option<&str>, ur: &UserRecord) -> PamResult {
    if session_type != Some("tty") {
        return Ok(());
    }
    if s.pam
        .getenv("TERM")
        .or_else(|| std::env::var("TERM").ok())
        .as_deref()
        == Some("dumb")
    {
        return Ok(());
    }
    // SAFETY: only asks questions about it, writes to it, and copes with it being closed.
    let stdout = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
    if !isatty_safe(stdout) {
        return Ok(());
    }

    // For the sequence at the end, when stdout may be closed. An O_PATH descriptor does not keep the terminal from
    // being hung up.
    let tty = match fd_reopen(stdout, OFlag::O_PATH | OFlag::O_CLOEXEC) {
        Ok(fd) => Some(fd_move_above_stdio(fd)),
        Err(e) => {
            s.debug_errno(e, "Failed to pin TTY, ignoring: %m");
            None
        }
    };

    let (osc, id) = osc_context_open_session(
        ur.user_name.as_deref(),
        s.pam.getenv("XDG_SESSION_ID").as_deref(),
    );
    loop_write(stdout, osc)
        .map_err(|e| s.error_errno(e, "Failed to write OSC sequence to TTY: %m"))?;

    s.pam.set_data_bytes(CONTEXT_ID, &id.bytes).map_err(|r| {
        s.pam.syslog_pam_error(
            LOG_ERR,
            r,
            "Failed to set PAM OSC sequence ID data: @PAMERR@",
        )
    })?;
    if let Some(tty) = tty {
        s.pam.set_data_fd(CONTEXT_FD, tty).map_err(|r| {
            s.pam.syslog_pam_error(
                LOG_ERR,
                r,
                "Failed to set PAM OSC sequence fd data: @PAMERR@",
            )
        })?;
    }
    Ok(())
}

pub fn close_osc_context(s: &Session) -> PamResult {
    let tty = s.pam.data_fd(CONTEXT_FD).map_err(|r| {
        s.pam
            .syslog_pam_error(LOG_ERR, r, "Failed to get PAM OSC context fd: @PAMERR@")
    })?;
    let Some(tty) = tty else { return Ok(()) };
    // SAFETY: only we set this, to 16 bytes.
    let id = unsafe { s.pam.data_bytes::<16>(CONTEXT_ID) }.map_err(|r| {
        s.pam.syslog_pam_error(
            LOG_ERR,
            r,
            "Failed to get PAM OSC context id data: @PAMERR@",
        )
    })?;
    let Some(bytes) = id else { return Ok(()) };

    // SAFETY: the descriptor belongs to the handle, which outlives this call.
    let tty = unsafe { BorrowedFd::borrow_raw(tty) };
    let fd = match fd_reopen(
        tty,
        OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
    ) {
        // login calls us with the standard descriptors closed, and others may write to those.
        Ok(fd) => fd_move_above_stdio(fd),
        Err(e) => {
            s.debug_errno(e, "Failed to reopen TTY, ignoring: %m");
            return Ok(());
        }
    };
    if !isatty_safe(fd.as_fd()) {
        return Ok(());
    }
    // The terminal may not take it anymore.
    if let Some(osc) = osc_context_close(Id128 { bytes })
        && let Err(e) = loop_write(fd.as_fd(), osc)
    {
        s.debug_errno(e, "Failed to write OSC sequence to TTY, ignoring: %m");
    }
    Ok(())
}
