//! `src/basic/audit-util.c`

use crate::fileio::read_full_virtual_file_string;
use crate::parse_util::safe_atou;
use crate::pidref::{PidRef, pidref_is_set, pidref_verify};
use crate::stat_util::proc_mounted;
use crate::user_util::parse_uid;
use crate::virt::in_container;
use crate::{Errno, Result};

pub const AUDIT_SESSION_INVALID: u32 = u32::MAX;

pub fn audit_session_is_valid(id: u32) -> bool {
    id > 0 && id != AUDIT_SESSION_INVALID
}

fn audit_read_field(pid: &PidRef, field: &str) -> Result<String> {
    if !pidref_is_set(pid) {
        return Err(Errno::ESRCH);
    }
    // Containers see the values of the host.
    if in_container() {
        return Err(Errno::ENODATA);
    }
    let s = match read_full_virtual_file_string(&format!("/proc/{}/{field}", pid.pid)) {
        Err(Errno::ENOENT) if proc_mounted() == Ok(false) => return Err(Errno::ENOSYS),
        r => r,
    };
    if !matches!(s, Ok(_) | Err(Errno::ENOENT)) {
        return s;
    }
    pidref_verify(pid)?;
    // If the process is still there, then the kernel does not support auditing.
    let s = s.map_err(|_e| Errno::ENODATA)?;
    Ok(s.trim_end_matches(['\n', '\r']).to_owned())
}

/// `ENODATA` if the process belongs to no session.
pub fn audit_session_from_pid(pid: &PidRef) -> Result<u32> {
    let u = safe_atou(&audit_read_field(pid, "sessionid")?)?;
    if audit_session_is_valid(u) {
        Ok(u)
    } else {
        Err(Errno::ENODATA)
    }
}

/// `ENODATA` if the process belongs to no session.
pub fn audit_loginuid_from_pid(pid: &PidRef) -> Result<libc::uid_t> {
    let s = audit_read_field(pid, "loginuid")?;
    if s == "4294967295" {
        Err(Errno::ENODATA)
    } else {
        parse_uid(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pidref::pidref_set_self;

    #[test]
    fn this_process() {
        let pid = pidref_set_self().unwrap();
        for r in [audit_session_from_pid(&pid), audit_loginuid_from_pid(&pid)] {
            assert!(matches!(r, Ok(_) | Err(Errno::ENODATA)), "{r:?}");
        }
        assert_eq!(audit_session_from_pid(&PidRef::NULL), Err(Errno::ESRCH));
    }
}
