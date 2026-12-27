//! Runs the tools that copy and download, and follows their progress.

use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::build_path::invoke_callout_binary;
use sd_basic::env_util::set_unset_env;
use sd_basic::parse_util::parse_errno;
use sd_basic::percent_util::parse_percent;
use sd_basic::pidref::{KillOnDrop, pidref_equal};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::signal_util::{signal_to_string, sigprocmask_many};
use sd_basic::string_util::{find_line_startswith, truncate_nl};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_warning,
    log_warning_errno,
};
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_event::{EventLoop, HasEventLoop, PRIORITY_NORMAL};
use sd_shared::event_util::{HasExit, event_add_signal, event_exit, event_loop};
use sd_shared::notify_recv::{notify_recv, notify_socket_prepare};

/// Gets the percentage.
pub type TransferProgress = Box<dyn FnMut(i32) -> Result>;

struct CalloutContext {
    event: EventLoop<CalloutContext>,
    /// 0 or a negative errno.
    exit_code: Option<i32>,
    callback: TransferProgress,
    /// Does not outlive us. Unset once it has been waited for.
    child: KillOnDrop,
    name: &'static str,
    /// 0 if the helper has not reported any.
    helper_errno: i32,
    notify_fd: OwnedFd,
}

impl HasEventLoop for CalloutContext {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for CalloutContext {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

fn helper_on_exit(ctx: &mut CalloutContext, status: ChildStatus) {
    ctx.child.pidref.take();
    let ChildStatus { code, status, .. } = status;
    let name = ctx.name;
    let r = if code == libc::CLD_EXITED {
        if status == libc::EXIT_SUCCESS {
            log_debug!("{name} succeeded.");
            0
        } else if ctx.helper_errno != 0 {
            log_error_errno!(
                Errno::from_raw(ctx.helper_errno),
                "{name} failed with exit status {status}"
            );
            -ctx.helper_errno
        } else {
            log_error!("{name} failed with exit status {status}.");
            -libc::EPROTO
        }
    } else {
        if matches!(code, libc::CLD_KILLED | libc::CLD_DUMPED) {
            log_error!("{name} terminated by signal {}.", signal_to_string(status));
        } else {
            log_error!("{name} failed due to unknown reason.");
        }
        -libc::EPROTO
    };
    event_exit(ctx, r);
}

fn helper_on_notify(ctx: &mut CalloutContext) -> Result {
    let (buf, sender_pid) = match notify_recv(&ctx.notify_fd) {
        Ok(message) => message,
        Err(Errno::EAGAIN) => return Ok(()),
        Err(e) => return Err(e),
    };
    if !pidref_equal(&ctx.child.pidref, &sender_pid) {
        log_warning!("Got notification datagram from unexpected peer, ignoring.");
        return Ok(());
    }

    if let Some(errno_str) = find_line_startswith(&buf, "ERRNO=").map(truncate_nl) {
        match parse_errno(errno_str) {
            Err(e) => {
                log_warning_errno!(e, "Got invalid errno value '{errno_str}', ignoring");
            }
            Ok(e) => {
                ctx.helper_errno = e;
                log_debug!(
                    "Got errno from callout: {e} ({})",
                    sd_basic::errno::errno_to_string(e)
                );
            }
        }
    }
    if let Some(progress_str) = find_line_startswith(&buf, "X_IMPORT_PROGRESS=").map(truncate_nl) {
        match parse_percent(progress_str) {
            Err(_) => log_warning!("Got invalid percent value '{progress_str}', ignoring."),
            Ok(progress) => (ctx.callback)(progress)?,
        }
    }
    Ok(())
}

const SIGNALS: [i32; 2] = [libc::SIGINT, libc::SIGTERM];

/// Blocked as long as there is a loop that handles them.
struct SignalsBlocked;

impl Drop for SignalsBlocked {
    fn drop(&mut self) {
        if let Err(e) = sigprocmask_many(libc::SIG_UNBLOCK, &SIGNALS) {
            log_debug_errno!(e, "Failed to unblock signals, ignoring");
        }
    }
}

pub(super) fn run_callout(
    name: &'static str,
    cmdline: &[&str],
    callback: TransferProgress,
) -> Result {
    let cmdline: Vec<String> = cmdline.iter().map(ToString::to_string).collect();
    let mut event = EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to create event"))?;

    // An interruption ends the helper, and is an error.
    let signals_blocked = SignalsBlocked;
    event_add_signal(&mut event, &SIGNALS, |ctx: &mut CalloutContext, _| {
        event_exit(ctx, -libc::ECANCELED);
        Ok(())
    })
    .map_err(|e| log_error_errno!(e, "Failed to register signal to event"))?;

    let prepare_failed = |e| log_error_errno!(e, "Failed to prepare notify socket");
    let (notify_fd, bind_name) = notify_socket_prepare().map_err(prepare_failed)?;
    let source = event
        .add_io(
            notify_fd.as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|ctx: &mut CalloutContext, _, _| helper_on_notify(ctx)),
        )
        .map_err(prepare_failed)?;
    event
        .set_priority(source, PRIORITY_NORMAL - 5)
        .map_err(prepare_failed)?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGTERM | ForkFlags::LOG;
    let pid = match pidref_safe_fork(name, flags)
        .map_err(|e| log_error_errno!(e, "Failed to fork process {name}"))?
    {
        ForkResult::Parent(pid) => pid,
        ForkResult::Child(_) => {
            if let Err(e) = set_unset_env("NOTIFY_SOCKET", Some(&bind_name), true) {
                log_error_errno!(e, "setenv() failed");
            } else {
                let e = invoke_callout_binary(&cmdline[0], &cmdline);
                log_error_errno!(e, "Failed to execute {} tool", cmdline[0]);
            }
            // SAFETY: the parent does not expect anything of the child but its exit status.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
    };

    let mut ctx = CalloutContext {
        event,
        exit_code: None,
        callback,
        child: KillOnDrop {
            pidref: pid.clone(),
            signal: libc::SIGKILL,
        },
        name,
        helper_errno: 0,
        notify_fd,
    };
    let r = add_child(
        &mut ctx,
        pid,
        Rc::new(|ctx: &mut CalloutContext, _, status| helper_on_exit(ctx, status)),
    )
    .map_err(|e| log_error_errno!(e, "Failed to add child process to event loop"))
    .and_then(|_| event_loop(&mut ctx));

    drop(ctx);
    drop(signals_blocked);
    match r? {
        code if code < 0 => Err(Errno::from_raw(-code)),
        _ => Ok(()),
    }
}
