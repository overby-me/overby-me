//! Children that do what could take long, e.g. copying files.

use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::io_util::loop_read;
use sd_basic::log::LOG_DEBUG;
use sd_basic::pidref::{PidRef, pidref_kill, pidref_wait_for_terminate_full};
use sd_basic::process_util::sigchld_code_to_string;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_bus::{BusResult, Message};
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_event::SourceId;
use sd_shared::log_full_synthetic;

use crate::machine::MachineId;
use crate::machined::{Link, Manager};

pub const OPERATIONS_MAX: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OperationId(u64);

pub enum OperationReply {
    Bus(Message),
    Varlink(Link),
}

/// Sends the reply if the child was successful. For D-Bus an error is one that was not sent yet, for Varlink it has to
/// be sent in any case and what is returned does not matter.
pub type OperationDone = fn(&mut Manager, &mut Operation, Result) -> BusResult;

pub struct Operation {
    machine: Option<MachineId>,
    pidref: PidRef,
    pub reply: Option<OperationReply>,
    errno_fd: OwnedFd,
    pub extra_fd: Option<OwnedFd>,
    event_source: SourceId,
    /// Without one the reply is empty.
    pub done: Option<OperationDone>,
}

fn read_operation_errno(si: ChildStatus, o: &Operation) -> Result {
    if si.code != libc::CLD_EXITED {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ESHUTDOWN,
            "Child died abnormally"
        ));
    }
    if si.status == libc::EXIT_SUCCESS {
        return Ok(());
    }
    let mut buf = [0; 4];
    let n = loop_read(o.errno_fd.as_fd(), &mut buf, false)
        .map_err(|e| log_debug_errno!(e, "Failed to read operation's errno"))?;
    if n != buf.len() {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EIO,
            "Received unexpectedly short message when reading operation's errno"
        ));
    }
    match i32::from_ne_bytes(buf) {
        r if r < 0 => Err(Errno::from_raw(-r)),
        _ => Ok(()),
    }
}

fn operation_done(m: &mut Manager, id: OperationId, si: ChildStatus) {
    let Some(mut o) = m.operations.shift_remove(&id) else {
        return;
    };
    log_debug!(
        "Operation {} is now complete with code={} status={}",
        o.pidref.pid,
        sigchld_code_to_string(si.code).unwrap_or("n/a"),
        si.status
    );
    o.pidref = PidRef::NULL;

    let r = read_operation_errno(si, &o);
    if let Err(e) = r {
        log_debug_errno!(e, "Operation failed");
    }

    match (&o.reply, o.done) {
        (Some(OperationReply::Bus(message)), done) => {
            let message = message.clone();
            let r = match (done, r) {
                (Some(done), r) => done(m, &mut o, r),
                (None, Err(e)) => Err(e.into()),
                (None, Ok(())) => {
                    if let Err(e) = message.reply_method_return(&()) {
                        log_error_errno!(e, "Failed to reply to dbus message");
                    }
                    Ok(())
                }
            };
            if let Err(e) = r
                && let Err(e) = message.reply_method_error(&e)
            {
                log_error_errno!(e, "Failed to reply to dbus message");
            }
        }
        (Some(OperationReply::Varlink(_)), Some(done)) => {
            let _ = done(m, &mut o, r);
        }
        (Some(OperationReply::Varlink(link)), None) => {
            let _ = match r {
                Err(e) => link.error_errno(e),
                Ok(()) => link.reply(()),
            };
        }
        (None, _) => (),
    }
    operation_release(m, id, &o);
}

fn kill_and_wait(pidref: &PidRef) {
    if pidref_kill(pidref, libc::SIGKILL).is_ok() {
        let _ = pidref_wait_for_terminate_full(pidref, USEC_INFINITY);
    }
}

/// Takes over the child, which is killed if that fails.
pub fn operation_new(
    m: &mut Manager,
    machine: Option<MachineId>,
    child: PidRef,
    errno_fd: OwnedFd,
) -> Result<OperationId> {
    m.last_operation += 1;
    let id = OperationId(m.last_operation);
    let handler = Rc::new(move |m: &mut Manager, _: &PidRef, si| operation_done(m, id, si));
    let event_source = match add_child(m, child.clone(), handler) {
        Ok(source) => source,
        Err(e) => {
            kill_and_wait(&child);
            return Err(e);
        }
    };
    log_debug!("Started new operation {}.", child.pid);
    m.operations.insert(
        id,
        Operation {
            machine,
            pidref: child,
            reply: None,
            errno_fd,
            extra_fd: None,
            event_source,
            done: None,
        },
    );
    if let Some(machine) = machine {
        m[machine].operations.push(id);
    }
    Ok(id)
}

fn operation_release(m: &mut Manager, id: OperationId, o: &Operation) {
    m.daemon.event.remove(o.event_source);
    if o.pidref.pid > 0 {
        kill_and_wait(&o.pidref);
    }
    if let Some(machine) = o.machine.and_then(|i| m.machine_mut(i)) {
        machine.operations.retain(|other| *other != id);
    }
}

/// Kills the child if it is still at it. Nobody gets a reply.
pub fn operation_free(m: &mut Manager, id: OperationId) {
    if let Some(o) = m.operations.shift_remove(&id) {
        operation_release(m, id, &o);
    }
}

pub fn operation_attach_bus_reply(m: &mut Manager, id: OperationId, message: &Message) {
    m.operations[&id].reply = Some(OperationReply::Bus(message.clone()));
}

pub fn operation_attach_varlink_reply(m: &mut Manager, id: OperationId, link: &Link) {
    m.operations[&id].reply = Some(OperationReply::Varlink(link.clone()));
}
