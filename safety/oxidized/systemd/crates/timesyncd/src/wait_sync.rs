//! systemd-time-wait-sync: `src/timesync/wait-sync.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use sd_basic::errno::errno_is_transient;
use sd_basic::inotify_util::{
    inotify_add_watch, inotify_add_watch_and_warn, inotify_events, inotify_init1,
};
use sd_basic::log::LOG_WARNING;
use sd_basic::time::{TimestampStyle, USEC_PER_SEC, Usec, format_timestamp_style, time_change_fd};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_warning_errno};
use sd_daemon_shared::daemon::{event_loop, set_signal_exit};
use sd_daemon_shared::{Daemon, application};
use sd_event::SourceId;
use sd_shared::main_func::{log_setup, main_function};

const DIR: &str = "/run/systemd/timesync";
const WATCHFILE: &str = "/run/systemd/timesync/synchronized";

struct ClockState {
    daemon: Daemon<ClockState>,
    /// Fires when the clock jumps.
    timerfd_event_source: Option<SourceId>,
    /// What adjtimex() returned.
    adjtime_state: i32,
    inotify_fd: OwnedFd,
    run_systemd_wd: i32,
    run_systemd_timesync_wd: Option<i32>,
    has_watchfile: bool,
}

application!(ClockState, daemon);

fn update_notify_run_systemd_timesync(s: &mut ClockState) {
    s.run_systemd_timesync_wd = inotify_add_watch(
        s.inotify_fd.as_fd(),
        DIR,
        libc::IN_CREATE | libc::IN_DELETE_SELF,
    )
    .ok();
}

fn inotify_handler(s: &mut ClockState) -> Result {
    let mut buffer = vec![0u8; 16 * 1024];
    let n = match nix::unistd::read(&s.inotify_fd, &mut buffer) {
        Err(e) if errno_is_transient(e) => return Ok(()),
        r => r.map_err(|e| log_warning_errno!(e, "Lost access to inotify"))?,
    };
    let events: Vec<(i32, u32)> = inotify_events(&buffer[..n], LOG_WARNING)
        .map(|e| (e.wd, e.mask))
        .collect();
    for (wd, mask) in events {
        if wd == s.run_systemd_wd {
            // The directory may be there now.
            if s.run_systemd_timesync_wd.is_none() {
                update_notify_run_systemd_timesync(s);
            }
        } else if Some(wd) == s.run_systemd_timesync_wd {
            if mask & libc::IN_DELETE_SELF != 0 {
                // SAFETY: a valid descriptor.
                unsafe { libc::inotify_rm_watch(s.inotify_fd.as_raw_fd(), wd) };
                s.run_systemd_timesync_wd = None;
            } else {
                clock_state_update(s);
            }
        }
    }
    Ok(())
}

/// Whether there is something to wait for. Watches the clock first, so that no change can be missed.
fn try_update(s: &mut ClockState) -> Result<bool> {
    s.daemon.event.drop_source(&mut s.timerfd_event_source);
    let fd = time_change_fd().map_err(|e| log_error_errno!(e, "Failed to create timerfd"))?;

    // SAFETY: plain integers, for which zero is a value.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes the structure; all zeros asks for the current state.
    let r = unsafe { libc::adjtimex(&raw mut tx) };
    s.adjtime_state =
        Errno::result(r).map_err(|e| log_error_errno!(e, "Failed to read adjtimex state"))?;

    let fraction = if tx.status & libc::STA_NANO != 0 {
        tx.time.tv_usec / 1000
    } else {
        tx.time.tv_usec
    };
    let t = tx.time.tv_sec as Usec * USEC_PER_SEC + fraction as Usec;
    log_info!(
        "adjtime state {} status {:x} time {}",
        s.adjtime_state,
        tx.status,
        format_timestamp_style(t, TimestampStyle::UsUtc)
            .as_deref()
            .unwrap_or("unrepresentable")
    );

    // The file counts even if the kernel does not know, as the clock may be right without ever having jumped.
    s.has_watchfile = std::path::Path::new(WATCHFILE).exists();
    if s.has_watchfile || s.adjtime_state != libc::TIME_ERROR {
        return Ok(false);
    }

    let handler = Rc::new(|s: &mut ClockState, _, _| {
        clock_state_update(s);
        Ok(())
    });
    let source = s
        .daemon
        .event
        .add_io_owned(fd, libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to create time change monitor source"))?;
    s.timerfd_event_source = Some(source);
    Ok(true)
}

fn clock_state_update(s: &mut ClockState) {
    match try_update(s) {
        Ok(true) => (),
        Ok(false) => s.daemon.exit(0),
        Err(e) => s.daemon.exit_on_failure(Err(e)),
    }
}

fn run(_: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    daemon.set_watchdog();
    let inotify_fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create inotify descriptor"))?;
    let run_systemd_wd =
        inotify_add_watch_and_warn(inotify_fd.as_fd(), "/run/systemd/", libc::IN_CREATE)?;
    let mut s = ClockState {
        daemon,
        timerfd_event_source: None,
        adjtime_state: 0,
        inotify_fd,
        run_systemd_wd,
        run_systemd_timesync_wd: None,
        has_watchfile: false,
    };
    set_signal_exit(&mut s)
        .map_err(|e| log_error_errno!(e, "Failed to enable SIGTERM/SIGINT handling"))?;
    let fd = s.inotify_fd.as_raw_fd();
    s.daemon
        .event
        .add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(|s, _, _| inotify_handler(s)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to create notify event source"))?;
    update_notify_run_systemd_timesync(&mut s);

    clock_state_update(&mut s);
    let r = event_loop(&mut s).map_err(|e| log_error_errno!(e, "Failed in event loop"));

    if s.has_watchfile {
        log_debug!("Exit enabled by: {WATCHFILE}");
    }
    if s.adjtime_state == libc::TIME_ERROR {
        log_info!("Exit without adjtimex synchronized.");
    }
    r
}

fn main() -> ExitCode {
    main_function(run)
}
