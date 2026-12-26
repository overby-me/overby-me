//! `src/shared/polkit-agent.c`: the agent that asks for passwords on the terminal while we wait for
//! polkit to authorize an operation.

use std::sync::{Mutex, PoisonError};

use nix::fcntl::OFlag;

use crate::errno::{Errno, Result};
use crate::exec_util::{fork_agent, shall_fork_agent};
use crate::io_util::fd_wait_for_event;
use crate::path_util::find_executable;
use crate::pidref::KillOnDrop;
use crate::time::USEC_INFINITY;

static AGENT: Mutex<Option<KillOnDrop>> = Mutex::new(None);

/// Starts the agent, unless we are root and do not need it, or there is no terminal. Returns whether
/// it was started.
pub fn polkit_agent_open() -> Result<bool> {
    use std::os::fd::{AsFd, AsRawFd};

    let mut agent = AGENT.lock().unwrap_or_else(PoisonError::into_inner);
    if agent.is_some() || nix::unistd::geteuid().is_root() || !shall_fork_agent()? {
        return Ok(false);
    }

    let pkttyagent = match find_executable("pkttyagent") {
        Ok(path) => path,
        Err(Errno::ENOENT) => {
            log_debug!("pkttyagent binary not available, ignoring.");
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine whether pkttyagent binary exists"
            ));
        }
    };

    let (reader, writer) = nix::unistd::pipe2(OFlag::empty())?;
    let notify_fd = writer.as_raw_fd().to_string();
    let argv = [
        pkttyagent,
        "--notify-fd".into(),
        notify_fd,
        "--fallback".into(),
    ];
    let pidref = fork_agent("(polkit-agent)", &argv, &[writer.as_raw_fd()])
        .map_err(|e| log_error_errno!(e, "Failed to fork polkit agent"))?;
    *agent = Some(KillOnDrop {
        pidref,
        signal: libc::SIGTERM,
    });

    // The agent closes its end of the pipe when it is ready.
    drop(writer);
    let _ = fd_wait_for_event(reader.as_fd(), libc::POLLHUP, USEC_INFINITY);
    Ok(true)
}

/// Tells the agent that we are done, and waits for it.
pub fn polkit_agent_close() {
    AGENT.lock().unwrap_or_else(PoisonError::into_inner).take();
}

/// For clients: `local` is whether they talk to the local system, `ask_password` whether they may ask.
pub fn polkit_agent_open_if_enabled(local: bool, ask_password: bool) -> Result<bool> {
    if local && ask_password {
        polkit_agent_open()
    } else {
        Ok(false)
    }
}

#[cfg(test)]
#[path = "tests/polkit_agent.rs"]
mod tests;
