//! src/portable/portabled-operation.c: what a child process does for a method call.

use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::pidref::{KillOnDrop, PidRef, pidref_set_pidfd};
use sd_basic::process_util::{read_errno, sigchld_code_to_string};
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_bus::names::SD_BUS_ERROR_FAILED;
use sd_bus::{BusResult, Error, Message};
use sd_daemon_shared::event_source::{ChildStatus, add_child};

use crate::Manager;

pub const OPERATIONS_MAX: usize = 64;

pub struct Operation {
    /// Ends with us.
    child: KillOnDrop,
    message: Message,
    errno_fd: OwnedFd,
}

/// What to reply, which is empty if all went well.
fn operation_result(o: &Operation, si: ChildStatus) -> BusResult {
    if si.code != libc::CLD_EXITED {
        return Err(Error::new(SD_BUS_ERROR_FAILED, "Child died abnormally."));
    }
    if si.status == libc::EXIT_SUCCESS {
        return Ok(());
    }
    read_errno(o.errno_fd.as_fd())?;
    Err(Error::new(SD_BUS_ERROR_FAILED, "Child failed."))
}

fn operation_done(m: &mut Manager, si: ChildStatus) {
    let code = sigchld_code_to_string(si.code).unwrap_or("n/a");
    log_debug!(
        "Operation {} is now complete with code={code} status={}",
        si.pid,
        si.status
    );

    let Some(i) = m
        .operations
        .iter()
        .position(|o| o.child.pidref.pid == si.pid)
    else {
        return;
    };
    let mut o = m.operations.remove(i);
    // It is reaped.
    o.child.pidref.take();

    let r = match operation_result(&o, si) {
        Ok(()) => o.message.reply_method_return(&()),
        Err(e) => o.message.reply_method_error(&e),
    };
    if let Err(e) = r {
        log_error_errno!(e, "Failed to reply to message");
    }
}

/// Replies to the message when the child ends. An error that it writes to the pipe is what the reply says then.
pub fn operation_new(
    m: &mut Manager,
    child: PidRef,
    message: &Message,
    errno_fd: OwnedFd,
) -> Result {
    let pidfd = child.pidfd().ok_or(Errno::EOPNOTSUPP)?;
    let kill = KillOnDrop {
        pidref: pidref_set_pidfd(pidfd)?,
        signal: libc::SIGKILL,
    };
    let pid = child.pid;
    add_child(
        m,
        child,
        Rc::new(|m: &mut Manager, _, si| operation_done(m, si)),
    )?;
    m.operations.push(Operation {
        child: kill,
        message: message.clone(),
        errno_fd,
    });
    log_debug!("Started new operation {pid}.");
    Ok(())
}
