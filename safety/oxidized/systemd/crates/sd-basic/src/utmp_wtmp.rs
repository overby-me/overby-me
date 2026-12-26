//! `src/shared/utmp-wtmp.c`: the databases of logins. That these files do not exist is fine, it is how
//! they are turned off.

use std::ffi::{CStr, c_char};

use libc::utmpx;

use crate::time::{USEC_PER_SEC, Usec, now};
use crate::{Errno, Result};

const UTMPX_FILE: &CStr = c"/var/run/utmp";
const WTMPX_FILE: &CStr = c"/var/log/wtmp";

unsafe extern "C" {
    fn updwtmpx(file: *const c_char, utx: *const utmpx);
}

/// Closes the database when dropped.
struct Utxent(());

impl Utxent {
    fn start() -> Self {
        // SAFETY: we are single threaded where this is used, as for all functions of this family.
        unsafe { libc::setutxent() };
        Self(())
    }
}

impl Drop for Utxent {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::endutxent() };
    }
}

fn empty() -> utmpx {
    // SAFETY: the structure consists of numbers.
    unsafe { std::mem::zeroed() }
}

/// strncpy(): not terminated if it does not fit.
fn copy(field: &mut [c_char], s: &str) {
    field.fill(0);
    for (c, b) in field.iter_mut().zip(s.bytes()) {
        *c = b as c_char;
    }
}

/// The end of the string is what makes it unique.
fn copy_suffix(field: &mut [c_char], s: &str) {
    let bytes = s.as_bytes();
    let start = if bytes.len() < field.len() {
        0
    } else {
        bytes.len() - field.len()
    };
    field.fill(0);
    for (c, b) in field.iter_mut().zip(&bytes[start..]) {
        *c = *b as c_char;
    }
}

/// 0 stands for the present.
fn init_timestamp(store: &mut utmpx, t: Usec) {
    let t = if t == 0 { now(libc::CLOCK_REALTIME) } else { t };
    store.ut_tv.tv_sec = (t / USEC_PER_SEC) as _;
    store.ut_tv.tv_usec = (t % USEC_PER_SEC) as _;
}

fn init_entry(store: &mut utmpx, t: Usec) {
    init_timestamp(store, t);
    if let Ok(uts) = nix::sys::utsname::uname() {
        copy(&mut store.ut_host, &uts.release().to_string_lossy());
    }
    copy(&mut store.ut_line, "~");
    copy(&mut store.ut_id, "~~");
}

/// There is one entry per type and ID in this one, which is replaced.
fn write_entry_utmp(store: &utmpx) -> Result {
    // SAFETY: the name is a constant, and we are single threaded as above.
    Errno::result(unsafe { libc::utmpxname(UTMPX_FILE.as_ptr()) })?;
    // Until the end, since closing the database may change errno.
    let _utxent = Utxent::start();
    Errno::clear();
    // SAFETY: the entry outlives the call, and we are single threaded as above.
    if !unsafe { libc::pututxline(store) }.is_null() {
        return Ok(());
    }
    match Errno::last() {
        e @ Errno::ENOENT => {
            log_debug_errno!(e, "Not writing utmp");
            Ok(())
        }
        e => Err(e),
    }
}

/// This is a log.
fn write_entry_wtmp(store: &utmpx) -> Result {
    Errno::clear();
    // SAFETY: the name is a constant, and the entry outlives the call.
    unsafe { updwtmpx(WTMPX_FILE.as_ptr(), store) };
    match Errno::last_raw() {
        0 => Ok(()),
        libc::ENOENT => {
            log_debug_errno!(Errno::ENOENT, "Not writing wtmp");
            Ok(())
        }
        libc::EROFS => {
            log_warning_errno!(Errno::EROFS, "Failed to write wtmp record, ignoring");
            Ok(())
        }
        e => Err(Errno::from_raw(e)),
    }
}

fn write_utmp_wtmp(store_utmp: &utmpx, store_wtmp: &utmpx) -> Result {
    let r = write_entry_utmp(store_utmp);
    let s = write_entry_wtmp(store_wtmp);
    r.and(s)
}

fn write_entry_both(store: &utmpx) -> Result {
    write_utmp_wtmp(store, store)
}

pub fn utmp_put_shutdown() -> Result {
    let mut store = empty();
    init_entry(&mut store, 0);
    store.ut_type = libc::RUN_LVL;
    copy(&mut store.ut_user, "shutdown");
    write_entry_both(&store)
}

/// 0 stands for the present.
pub fn utmp_put_reboot(t: Usec) -> Result {
    let mut store = empty();
    init_entry(&mut store, t);
    store.ut_type = libc::BOOT_TIME;
    copy(&mut store.ut_user, "reboot");
    write_entry_both(&store)
}

/// Writes the entries init, getty and login would write, up to the one of type `ut_type`.
/// `USER_PROCESS` needs a user.
pub fn utmp_put_init_process(
    id: &str,
    pid: libc::pid_t,
    sid: libc::pid_t,
    line: Option<&str>,
    ut_type: libc::c_short,
    user: Option<&str>,
) -> Result {
    let mut store = empty();
    store.ut_type = libc::INIT_PROCESS;
    store.ut_pid = pid;
    store.ut_session = sid as _;
    init_timestamp(&mut store, 0);
    copy_suffix(&mut store.ut_id, id);
    if let Some(line) = line {
        copy(&mut store.ut_line, line);
    }
    write_entry_both(&store)?;

    if matches!(ut_type, libc::LOGIN_PROCESS | libc::USER_PROCESS) {
        store.ut_type = libc::LOGIN_PROCESS;
        write_entry_both(&store)?;
    }
    if ut_type == libc::USER_PROCESS {
        store.ut_type = libc::USER_PROCESS;
        let n = store.ut_user.len() - 1;
        copy(&mut store.ut_user[..n], user.ok_or(Errno::EINVAL)?);
        write_entry_both(&store)?;
    }
    Ok(())
}

/// Closes the entry, if it is there and about this process.
pub fn utmp_put_dead_process(id: &str, pid: libc::pid_t, code: i32, status: i32) -> Result {
    let _utxent = Utxent::start();
    // Finds the other types of processes as well.
    let mut lookup = empty();
    lookup.ut_type = libc::INIT_PROCESS;
    copy_suffix(&mut lookup.ut_id, id);

    // SAFETY: the entry outlives the call, and we are single threaded as above.
    let found = unsafe { libc::getutxid(&raw const lookup) };
    // SAFETY: null, or a static buffer, which is copied right away.
    let Some(mut store) = unsafe { found.as_ref() }.copied() else {
        return Ok(());
    };
    if store.ut_pid != pid {
        return Ok(());
    }

    store.ut_type = libc::DEAD_PROCESS;
    store.ut_exit.e_termination = code as _;
    store.ut_exit.e_exit = status as _;
    store.ut_user.fill(0);
    store.ut_host.fill(0);
    store.ut_tv.tv_sec = 0;
    store.ut_tv.tv_usec = 0;

    let mut store_wtmp = store;
    init_timestamp(&mut store_wtmp, 0);
    write_utmp_wtmp(&store, &store_wtmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(field: &[c_char]) -> Vec<u8> {
        field.iter().map(|c| *c as u8).collect()
    }

    #[test]
    fn long_ids_keep_their_end() {
        let mut id = [1; 4];
        copy_suffix(&mut id, "tty10");
        assert_eq!(text(&id), b"ty10");
        copy_suffix(&mut id, "tty1");
        assert_eq!(text(&id), b"tty1");
        copy_suffix(&mut id, "cu");
        assert_eq!(text(&id), b"cu\0\0");
        copy(&mut id, "tty10");
        assert_eq!(text(&id), b"tty1");
    }
}
