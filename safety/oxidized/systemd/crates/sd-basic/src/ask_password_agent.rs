//! `src/shared/ask-password-agent.c`: the agent that answers password queries of the system on the
//! terminal while we wait for a job.

use std::sync::{Mutex, PoisonError};

use crate::errno::Result;
use crate::exec_util::{fork_agent, shall_fork_agent};
use crate::pidref::KillOnDrop;

const SYSTEMD_TTY_ASK_PASSWORD_AGENT_BINARY_PATH: &str = "/usr/bin/systemd-tty-ask-password-agent";

static AGENT: Mutex<Option<KillOnDrop>> = Mutex::new(None);

/// Starts the agent, unless there is no terminal. Returns whether it was started.
pub fn ask_password_agent_open() -> Result<bool> {
    let mut agent = AGENT.lock().unwrap_or_else(PoisonError::into_inner);
    if agent.is_some() || !shall_fork_agent()? {
        return Ok(false);
    }
    let argv = [
        SYSTEMD_TTY_ASK_PASSWORD_AGENT_BINARY_PATH.into(),
        "--watch".into(),
    ];
    let pidref = fork_agent("(sd-askpwagent)", &argv, &[])
        .map_err(|e| log_error_errno!(e, "Failed to fork TTY ask password agent"))?;
    *agent = Some(KillOnDrop {
        pidref,
        signal: libc::SIGTERM,
    });
    Ok(true)
}

/// Tells the agent that we are done, and waits for it.
pub fn ask_password_agent_close() {
    AGENT.lock().unwrap_or_else(PoisonError::into_inner).take();
}

/// For clients: `local` is whether they talk to the local system, `ask_password` whether they may ask.
pub fn ask_password_agent_open_if_enabled(local: bool, ask_password: bool) -> Result<bool> {
    if local && ask_password {
        ask_password_agent_open()
    } else {
        Ok(false)
    }
}

#[cfg(test)]
#[path = "tests/ask_password_agent.rs"]
pub(crate) mod tests;
