//! `src/shared/killall.c`: getting rid of all processes before going down.

use std::fs::File;
use std::io::Read;

use indexmap::IndexSet;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};

use crate::cgroup_util::{cg_get_xattr_bool, cg_pidref_get_path};
use crate::errno::{Errno, Result, errno_is_not_supported};
use crate::initrd_util::in_initrd;
use crate::pidref::{PidRef, pidref_kill, pidref_set_pid, pidref_verify};
use crate::process_util::{
    pid_get_comm, pidref_from_same_root_fs, pidref_get_comm, pidref_get_uid,
    pidref_is_kernel_thread, proc_dir_pids, procfs_file,
};
use crate::signal_util::{sigprocmask, sigset_new};
use crate::string_util::{strextend_with_separator, strna};
use crate::terminal_util::get_ctty_devnr;
use crate::time::{USEC_PER_SEC, Usec, now, timespec_store, usec_add};

/// A storage daemon the root file system needs, see <https://systemd.io/ROOT_STORAGE_DAEMONS>.
fn argv_has_at(pid: &PidRef) -> Result<bool> {
    let p = procfs_file(pid.pid, "cmdline");
    let mut f =
        File::open(&p).map_err(|e| crate::log_debug_errno!(e, "Failed to open {p}, ignoring"))?;
    // Stays 0 if the command line is empty.
    let mut c = [0u8];
    let _ = f.read(&mut c);

    pidref_verify(pid)
        .map_err(|e| crate::log_debug_errno!(e, "Failed to verify pid {}, ignoring", pid.pid))?;
    Ok(c[0] == b'@')
}

fn is_in_survivor_cgroup(pid: &PidRef) -> bool {
    let cgroup_path = match cg_pidref_get_path(pid) {
        Ok(path) => path,
        Err(Errno::EUNATCH) => {
            crate::log_warning_errno_field!(
                Errno::EUNATCH,
                "Process {} appears to originate in foreign namespace, ignoring.",
                pid.pid
            );
            return true;
        }
        Err(e) => {
            crate::log_warning_errno!(
                e,
                "Failed to get cgroup path of process {}, ignoring",
                pid.pid
            );
            return false;
        }
    };
    match cg_get_xattr_bool(&cgroup_path, "user.survive_final_kill_signal") {
        Ok(b) => b,
        Err(e) => {
            if !matches!(e, Errno::ENODATA | Errno::ENOENT) && !errno_is_not_supported(e) {
                crate::log_debug_errno!(
                    e,
                    "Failed to get survive_final_kill_signal xattr of {cgroup_path}, ignoring"
                );
            }
            false
        }
    }
}

/// Everything that cannot be determined about a process speaks for leaving it alone.
fn ignore_proc(pid: &PidRef, warn_rootfs: bool) -> bool {
    if pid.pid == 1 || pidref_is_kernel_thread(pid) != Ok(false) || is_in_survivor_cgroup(pid) {
        return true;
    }
    match pidref_get_uid(pid) {
        Err(_) => return true,
        Ok(uid) if uid != 0 => return false,
        Ok(_) => {}
    }
    if argv_has_at(pid) == Ok(false) {
        return false;
    }

    if warn_rootfs && pidref_from_same_root_fs(Some(pid), None) == Ok(true) {
        let comm = pidref_get_comm(pid).ok();
        crate::log_notice!(
            "Process {} ({}) has been marked to be excluded from killing. It is running from the root file system, and \
             thus likely to block re-mounting of the root file system to read-only. Please consider moving it into an \
             initrd file system instead.",
            pid.pid,
            strna(comm.as_deref())
        );
    }
    true
}

fn log_children_not_yet_killed(pids: &IndexSet<libc::pid_t>) {
    let mut lst_child = String::new();
    for pid in pids {
        let child = match pid_get_comm(*pid) {
            Ok(comm) => format!("{pid} ({comm})"),
            Err(_) => pid.to_string(),
        };
        strextend_with_separator(&mut lst_child, ", ", &child);
    }
    if !lst_child.is_empty() {
        crate::log_warning!("Waiting for process: {lst_child}");
    }
}

/// Returns how many are still alive after the timeout.
fn wait_for_children(
    mut pids: IndexSet<libc::pid_t>,
    mask: &libc::sigset_t,
    timeout: Usec,
) -> Result<usize> {
    if pids.is_empty() {
        return Ok(0);
    }

    let mut n = now(libc::CLOCK_MONOTONIC);
    let until = usec_add(n, timeout);
    let mut date_log_child = Some(usec_add(n, 10 * USEC_PER_SEC));
    if date_log_child > Some(until) {
        date_log_child = Some(usec_add(n, timeout / 2));
    }

    loop {
        loop {
            match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(Errno::ECHILD) => break,
                Ok(status) => {
                    if let Some(pid) = status.pid() {
                        pids.shift_remove(&pid.as_raw());
                    }
                }
                Err(e) => return Err(crate::log_error_errno!(e, "waitpid() failed")),
            }
        }

        // Some may not be our children, so check explicitly.
        // SAFETY: signal 0 only checks for existence.
        pids.retain(|pid| Errno::result(unsafe { libc::kill(*pid, 0) }) != Err(Errno::ESRCH));
        if pids.is_empty() {
            return Ok(0);
        }

        n = now(libc::CLOCK_MONOTONIC);
        if date_log_child.is_some_and(|date| n >= date) {
            log_children_not_yet_killed(&pids);
            date_log_child = None;
        }
        if n >= until {
            return Ok(pids.len());
        }

        let ts = timespec_store((until - n).min(date_log_child.map_or(Usec::MAX, |date| date - n)));
        // SAFETY: both structures are valid, and nothing is written.
        match Errno::result(unsafe {
            libc::sigtimedwait(mask, std::ptr::null_mut(), &raw const ts)
        }) {
            Ok(libc::SIGCHLD) | Err(Errno::EAGAIN) => {}
            Ok(_) => crate::log_warning!("sigtimedwait() returned unexpected signal."),
            Err(e) => return Err(crate::log_error_errno!(e, "sigtimedwait() failed")),
        }
    }
}

/// Returns the processes the signal was sent to.
fn killall(sig: i32, send_sighup: bool) -> Result<IndexSet<libc::pid_t>> {
    let mut killed = IndexSet::new();
    let failed = |e| crate::log_warning_errno!(e, "Failed to enumerate /proc/");

    // Not proc_dir_pidrefs(): that many descriptors could exceed our limit.
    for pid in proc_dir_pids().map_err(failed)? {
        let pidref = match pidref_set_pid(pid) {
            Ok(pidref) => pidref,
            Err(Errno::ESRCH) => continue,
            Err(e) => return Err(failed(e)),
        };
        if ignore_proc(&pidref, sig == libc::SIGKILL && !in_initrd()) {
            continue;
        }

        if sig == libc::SIGKILL {
            let comm = pidref_get_comm(&pidref).ok();
            crate::log_notice!("Sending SIGKILL to PID {pid} ({}).", strna(comm.as_deref()));
        }

        match pidref_kill(&pidref, sig) {
            Ok(()) => {
                killed.insert(pid);
            }
            Err(Errno::ESRCH) => {}
            Err(e) => {
                crate::log_warning_errno!(e, "Could not kill {pid}, ignoring");
            }
        }

        // Shells ignore SIGTERM but react to SIGHUP. Daemons, which might take it for a request to
        // reload, have no terminal. It comes second so that SIGTERM is always first in the queue.
        if send_sighup && get_ctty_devnr(pid).is_ok() {
            let _ = pidref_kill(&pidref, libc::SIGHUP);
        }
    }
    Ok(killed)
}

fn kill_all_processes(sig: i32, name: &str) {
    // SAFETY: does not affect ourselves.
    match Errno::result(unsafe { libc::kill(-1, sig) }) {
        Ok(_) | Err(Errno::ESRCH) => {}
        Err(e) => {
            crate::log_warning_errno!(e, "kill(-1, {name}) failed");
        }
    }
}

/// Sends the signal to all processes but the ones that have to survive. Returns how many got it,
/// or if `wait_for_exit`, how many are still alive after the timeout.
pub fn broadcast_signal(
    sig: i32,
    wait_for_exit: bool,
    send_sighup: bool,
    timeout: Usec,
) -> Result<usize> {
    let mask = sigset_new(&[libc::SIGCHLD])?;
    let oldmask = sigprocmask(libc::SIG_BLOCK, Some(&mask))?;

    kill_all_processes(libc::SIGSTOP, "SIGSTOP");
    let killed = killall(sig, send_sighup);
    kill_all_processes(libc::SIGCONT, "SIGCONT");

    let r = match killed {
        Ok(pids) if wait_for_exit => wait_for_children(pids, &mask, timeout),
        r => r.map(|pids| pids.len()),
    };
    sigprocmask(libc::SIG_SETMASK, Some(&oldmask))?;
    r
}
