//! Who somebody is: what the bus, the kernel and /proc know about a peer (bus-creds.c).

use sd_basic::audit_util::{audit_loginuid_from_pid, audit_session_from_pid};
use sd_basic::bus_label::bus_label_unescape;
use sd_basic::cgroup_util::*;
use sd_basic::errno::{errno_is_privilege, errno_of};
use sd_basic::parse_util::parse_pid;
use sd_basic::pidref::{PidRef, pidref_set_pid, pidref_set_pidfd, pidref_verify};
use sd_basic::terminal_util::get_ctty;
use sd_basic::{Errno, Result};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

pub const SD_BUS_CREDS_PID: u64 = 1 << 0;
pub const SD_BUS_CREDS_TID: u64 = 1 << 1;
pub const SD_BUS_CREDS_PPID: u64 = 1 << 2;
pub const SD_BUS_CREDS_UID: u64 = 1 << 3;
pub const SD_BUS_CREDS_EUID: u64 = 1 << 4;
pub const SD_BUS_CREDS_SUID: u64 = 1 << 5;
pub const SD_BUS_CREDS_FSUID: u64 = 1 << 6;
pub const SD_BUS_CREDS_GID: u64 = 1 << 7;
pub const SD_BUS_CREDS_EGID: u64 = 1 << 8;
pub const SD_BUS_CREDS_SGID: u64 = 1 << 9;
pub const SD_BUS_CREDS_FSGID: u64 = 1 << 10;
pub const SD_BUS_CREDS_SUPPLEMENTARY_GIDS: u64 = 1 << 11;
pub const SD_BUS_CREDS_COMM: u64 = 1 << 12;
pub const SD_BUS_CREDS_TID_COMM: u64 = 1 << 13;
pub const SD_BUS_CREDS_EXE: u64 = 1 << 14;
pub const SD_BUS_CREDS_CMDLINE: u64 = 1 << 15;
pub const SD_BUS_CREDS_CGROUP: u64 = 1 << 16;
pub const SD_BUS_CREDS_UNIT: u64 = 1 << 17;
pub const SD_BUS_CREDS_SLICE: u64 = 1 << 18;
pub const SD_BUS_CREDS_USER_UNIT: u64 = 1 << 19;
pub const SD_BUS_CREDS_USER_SLICE: u64 = 1 << 20;
pub const SD_BUS_CREDS_SESSION: u64 = 1 << 21;
pub const SD_BUS_CREDS_OWNER_UID: u64 = 1 << 22;
pub const SD_BUS_CREDS_EFFECTIVE_CAPS: u64 = 1 << 23;
pub const SD_BUS_CREDS_PERMITTED_CAPS: u64 = 1 << 24;
pub const SD_BUS_CREDS_INHERITABLE_CAPS: u64 = 1 << 25;
pub const SD_BUS_CREDS_BOUNDING_CAPS: u64 = 1 << 26;
pub const SD_BUS_CREDS_SELINUX_CONTEXT: u64 = 1 << 27;
pub const SD_BUS_CREDS_AUDIT_SESSION_ID: u64 = 1 << 28;
pub const SD_BUS_CREDS_AUDIT_LOGIN_UID: u64 = 1 << 29;
pub const SD_BUS_CREDS_TTY: u64 = 1 << 30;
pub const SD_BUS_CREDS_UNIQUE_NAME: u64 = 1 << 31;
pub const SD_BUS_CREDS_WELL_KNOWN_NAMES: u64 = 1 << 32;
pub const SD_BUS_CREDS_DESCRIPTION: u64 = 1 << 33;
pub const SD_BUS_CREDS_PIDFD: u64 = 1 << 34;
/// Allows to fill the gaps from /proc. What is found there can be about another process by then, so it
/// must never decide about access.
pub const SD_BUS_CREDS_AUGMENT: u64 = 1 << 63;
pub const SD_BUS_CREDS_ALL: u64 = (1 << 35) - 1;

/// What is needed to decide per method who may call it.
pub(crate) const CREDS_FOR_ACCESS_CONTROL: u64 =
    SD_BUS_CREDS_UID | SD_BUS_CREDS_EUID | SD_BUS_CREDS_EFFECTIVE_CAPS;

const CGROUP_DERIVED: u64 = SD_BUS_CREDS_CGROUP
    | SD_BUS_CREDS_UNIT
    | SD_BUS_CREDS_USER_UNIT
    | SD_BUS_CREDS_SLICE
    | SD_BUS_CREDS_USER_SLICE
    | SD_BUS_CREDS_SESSION
    | SD_BUS_CREDS_OWNER_UID;

#[derive(Debug, Default)]
pub struct Creds {
    /// Which of the fields are known, `SD_BUS_CREDS_*`.
    pub mask: u64,
    /// Which of them come from /proc.
    pub augmented: u64,

    pub(crate) uid: u32,
    pub(crate) euid: u32,
    pub(crate) suid: u32,
    pub(crate) fsuid: u32,
    pub(crate) gid: u32,
    pub(crate) egid: u32,
    pub(crate) sgid: u32,
    pub(crate) fsgid: u32,
    pub(crate) supplementary_gids: Vec<u32>,

    pub(crate) ppid: libc::pid_t,
    pub(crate) pid: libc::pid_t,
    pub(crate) tid: libc::pid_t,
    pub(crate) pidfd: Option<OwnedFd>,

    pub(crate) comm: Option<String>,
    pub(crate) tid_comm: Option<String>,
    pub(crate) exe: Option<String>,
    pub(crate) cmdline: Option<Vec<String>>,

    pub(crate) cgroup: Option<String>,
    cgroup_root: String,

    pub(crate) tty: Option<String>,

    /// Inheritable, permitted, effective, bounding.
    capability: [u64; 4],

    pub(crate) audit_session_id: Option<u32>,
    pub(crate) audit_login_uid: Option<u32>,

    pub(crate) label: Option<String>,
    pub(crate) unique_name: Option<String>,
    pub(crate) well_known_names: Vec<String>,
    pub(crate) description: Option<String>,
}

macro_rules! getters {
    ($($name:ident: $t:ty, $field:ident, $mask:ident;)*) => {$(
        /// ENODATA if it is not known.
        pub fn $name(&self) -> Result<$t> {
            self.known($mask)?;
            Ok(self.$field)
        }
    )*};
}

macro_rules! optional_getters {
    ($($name:ident: $t:ty, $field:ident, $mask:ident;)*) => {$(
        /// ENODATA if it is not known, ENXIO if it is known that there is none.
        pub fn $name(&self) -> Result<$t> {
            self.known($mask)?;
            self.$field.as_deref().ok_or(Errno::ENXIO)
        }
    )*};
}

macro_rules! cgroup_getters {
    ($($name:ident, $f:ident, $mask:ident;)*) => {$(
        /// ENODATA if it is not known, ENXIO if it is known that there is none.
        pub fn $name(&self) -> Result<String> {
            self.known($mask)?;
            $f(self.shifted_cgroup()?)
        }
    )*};
}

impl Creds {
    fn known(&self, mask: u64) -> Result {
        if self.mask & mask == 0 {
            return Err(Errno::ENODATA);
        }
        Ok(())
    }

    getters! {
        uid: u32, uid, SD_BUS_CREDS_UID;
        euid: u32, euid, SD_BUS_CREDS_EUID;
        suid: u32, suid, SD_BUS_CREDS_SUID;
        fsuid: u32, fsuid, SD_BUS_CREDS_FSUID;
        gid: u32, gid, SD_BUS_CREDS_GID;
        egid: u32, egid, SD_BUS_CREDS_EGID;
        sgid: u32, sgid, SD_BUS_CREDS_SGID;
        fsgid: u32, fsgid, SD_BUS_CREDS_FSGID;
        pid: libc::pid_t, pid, SD_BUS_CREDS_PID;
        tid: libc::pid_t, tid, SD_BUS_CREDS_TID;
    }

    optional_getters! {
        comm: &str, comm, SD_BUS_CREDS_COMM;
        tid_comm: &str, tid_comm, SD_BUS_CREDS_TID_COMM;
        exe: &str, exe, SD_BUS_CREDS_EXE;
        cmdline: &[String], cmdline, SD_BUS_CREDS_CMDLINE;
        cgroup: &str, cgroup, SD_BUS_CREDS_CGROUP;
        tty: &str, tty, SD_BUS_CREDS_TTY;
        selinux_context: &str, label, SD_BUS_CREDS_SELINUX_CONTEXT;
        unique_name: &str, unique_name, SD_BUS_CREDS_UNIQUE_NAME;
    }

    cgroup_getters! {
        unit, cg_path_get_unit, SD_BUS_CREDS_UNIT;
        user_unit, cg_path_get_user_unit, SD_BUS_CREDS_USER_UNIT;
        slice, cg_path_get_slice, SD_BUS_CREDS_SLICE;
        user_slice, cg_path_get_user_slice, SD_BUS_CREDS_USER_SLICE;
        session, cg_path_get_session, SD_BUS_CREDS_SESSION;
    }

    pub fn owner_uid(&self) -> Result<u32> {
        self.known(SD_BUS_CREDS_OWNER_UID)?;
        cg_path_get_owner_uid(self.shifted_cgroup()?)
    }

    /// ENXIO for PID 1, which has no parent.
    pub fn ppid(&self) -> Result<libc::pid_t> {
        self.known(SD_BUS_CREDS_PPID)?;
        if self.ppid == 0 {
            return Err(Errno::ENXIO);
        }
        Ok(self.ppid)
    }

    pub fn pidfd(&self) -> Result<&OwnedFd> {
        self.known(SD_BUS_CREDS_PIDFD)?;
        self.pidfd.as_ref().ok_or(Errno::ENODATA)
    }

    pub fn supplementary_gids(&self) -> Result<&[u32]> {
        self.known(SD_BUS_CREDS_SUPPLEMENTARY_GIDS)?;
        Ok(&self.supplementary_gids)
    }

    pub fn audit_session_id(&self) -> Result<u32> {
        self.known(SD_BUS_CREDS_AUDIT_SESSION_ID)?;
        self.audit_session_id.ok_or(Errno::ENXIO)
    }

    pub fn audit_login_uid(&self) -> Result<u32> {
        self.known(SD_BUS_CREDS_AUDIT_LOGIN_UID)?;
        self.audit_login_uid.ok_or(Errno::ENXIO)
    }

    pub fn well_known_names(&self) -> Result<&[String]> {
        self.known(SD_BUS_CREDS_WELL_KNOWN_NAMES)?;
        Ok(&self.well_known_names)
    }

    /// What the peer calls its connection.
    pub fn description(&self) -> Result<String> {
        self.known(SD_BUS_CREDS_DESCRIPTION)?;
        let d = self.description.as_deref().ok_or(Errno::ENODATA)?;
        Ok(bus_label_unescape(d))
    }

    fn has_cap(&self, set: usize, capability: u32) -> bool {
        capability < 64 && self.capability[set] & (1 << capability) != 0
    }

    pub fn has_effective_cap(&self, capability: u32) -> Result<bool> {
        self.known(SD_BUS_CREDS_EFFECTIVE_CAPS)?;
        Ok(self.has_cap(2, capability))
    }

    pub fn has_permitted_cap(&self, capability: u32) -> Result<bool> {
        self.known(SD_BUS_CREDS_PERMITTED_CAPS)?;
        Ok(self.has_cap(1, capability))
    }

    pub fn has_inheritable_cap(&self, capability: u32) -> Result<bool> {
        self.known(SD_BUS_CREDS_INHERITABLE_CAPS)?;
        Ok(self.has_cap(0, capability))
    }

    pub fn has_bounding_cap(&self, capability: u32) -> Result<bool> {
        self.known(SD_BUS_CREDS_BOUNDING_CAPS)?;
        Ok(self.has_cap(3, capability))
    }

    /// Relative to where the init system has its root, for when we are in a container.
    fn shifted_cgroup(&self) -> Result<&str> {
        let cgroup = self.cgroup.as_deref().ok_or(Errno::ENODATA)?;
        cg_shift_path(cgroup, Some(&self.cgroup_root))
    }

    /// `sd_bus_creds_new_from_pid()`: everything in `mask` that /proc has.
    pub fn new_from_pid(pid: libc::pid_t, mask: u64) -> Result<Self> {
        if pid < 0 {
            return Err(Errno::EINVAL);
        }
        Self::new_from_pidref(&pidref_set_pid(pid)?, mask)
    }

    /// `sd_bus_creds_new_from_pidfd()`
    pub fn new_from_pidfd(pidfd: BorrowedFd<'_>, mask: u64) -> Result<Self> {
        Self::new_from_pidref(&pidref_set_pidfd(pidfd)?, mask)
    }

    pub fn new_from_pidref(pidref: &PidRef, mask: u64) -> Result<Self> {
        if mask & !SD_BUS_CREDS_AUGMENT > SD_BUS_CREDS_ALL {
            return Err(Errno::EOPNOTSUPP);
        }
        let mut c = Self::default();
        c.add_more(mask | SD_BUS_CREDS_AUGMENT, Some(pidref))?;
        pidref_verify(pidref)?;
        Ok(c)
    }

    /// `bus_creds_add_more()`: fills what is missing of `mask` from /proc, if it says to.
    #[expect(
        clippy::too_many_lines,
        reason = "one step per field after the other, as in bus_creds_add_more()"
    )]
    pub(crate) fn add_more(&mut self, mask: u64, pidref: Option<&PidRef>) -> Result {
        if mask & SD_BUS_CREDS_AUGMENT == 0 {
            return Ok(());
        }

        let own_pidref;
        let pidref = if let Some(pidref) = pidref {
            if self.mask & SD_BUS_CREDS_PID != 0 && self.pid != pidref.pid {
                return Err(Errno::EBUSY);
            }
            self.pid = pidref.pid;
            self.mask |= SD_BUS_CREDS_PID;
            pidref
        } else if self.mask & SD_BUS_CREDS_PIDFD != 0 {
            own_pidref = pidref_set_pidfd(self.pidfd()?.as_fd())?;
            &own_pidref
        } else if self.mask & SD_BUS_CREDS_PID != 0 {
            own_pidref = pidref_set_pid(self.pid)?;
            &own_pidref
        } else {
            return Ok(());
        };
        let pid = pidref.pid;

        let missing = mask
            & !(self.mask
                | SD_BUS_CREDS_PID
                | SD_BUS_CREDS_TID
                | SD_BUS_CREDS_UNIQUE_NAME
                | SD_BUS_CREDS_WELL_KNOWN_NAMES
                | SD_BUS_CREDS_DESCRIPTION
                | SD_BUS_CREDS_AUGMENT);
        if missing == 0 {
            return Ok(());
        }

        if missing & SD_BUS_CREDS_PIDFD != 0
            && let Some(fd) = &pidref.fd
        {
            self.pidfd = Some(fd.try_clone().map_err(|e| errno_of(&e))?);
            self.mask |= SD_BUS_CREDS_PIDFD;
        }

        let proc = |name: &str| {
            std::fs::read(format!("/proc/{pid}/{name}")).map_err(|e| match errno_of(&e) {
                Errno::ENOENT => Errno::ESRCH,
                e => e,
            })
        };
        let line = |b: Vec<u8>| {
            let b = b.split(|c| *c == b'\n' || *c == 0).next().unwrap_or(&[]);
            String::from_utf8_lossy(b).into_owned()
        };

        const FROM_STATUS: u64 = SD_BUS_CREDS_PPID
            | SD_BUS_CREDS_UID
            | SD_BUS_CREDS_EUID
            | SD_BUS_CREDS_SUID
            | SD_BUS_CREDS_FSUID
            | SD_BUS_CREDS_GID
            | SD_BUS_CREDS_EGID
            | SD_BUS_CREDS_SGID
            | SD_BUS_CREDS_FSGID
            | SD_BUS_CREDS_SUPPLEMENTARY_GIDS
            | SD_BUS_CREDS_EFFECTIVE_CAPS
            | SD_BUS_CREDS_INHERITABLE_CAPS
            | SD_BUS_CREDS_PERMITTED_CAPS
            | SD_BUS_CREDS_BOUNDING_CAPS;
        if missing & FROM_STATUS != 0 {
            match proc("status") {
                Ok(b) => self.parse_status(missing, &String::from_utf8_lossy(&b))?,
                Err(e) if errno_is_privilege(e) => (),
                Err(e) => return Err(e),
            }
        }

        if missing & SD_BUS_CREDS_SELINUX_CONTEXT != 0 {
            match proc("attr/current") {
                Ok(b) => {
                    self.label = Some(line(b));
                    self.mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
                }
                Err(Errno::ESRCH | Errno::EINVAL | Errno::EPERM | Errno::EACCES) => (),
                Err(e) => return Err(e),
            }
        }

        if missing & SD_BUS_CREDS_COMM != 0 {
            match proc("comm") {
                Ok(b) => {
                    self.comm = Some(line(b));
                    self.mask |= SD_BUS_CREDS_COMM;
                }
                Err(e) if errno_is_privilege(e) => (),
                Err(e) => return Err(e),
            }
        }

        if missing & SD_BUS_CREDS_EXE != 0 {
            match std::fs::read_link(format!("/proc/{pid}/exe")).map_err(|e| errno_of(&e)) {
                Ok(p) => {
                    let p = p.to_string_lossy().into_owned();
                    self.exe = Some(p.strip_suffix(" (deleted)").unwrap_or(&p).into());
                    self.mask |= SD_BUS_CREDS_EXE;
                }
                // Either the process is gone, which we notice below, or it is a kernel thread.
                Err(Errno::ENOENT | Errno::ESRCH) => {
                    self.exe = None;
                    self.mask |= SD_BUS_CREDS_EXE;
                }
                Err(e) if errno_is_privilege(e) => (),
                Err(e) => return Err(e),
            }
        }

        if missing & SD_BUS_CREDS_CMDLINE != 0 {
            match proc("cmdline") {
                Ok(b) => {
                    let b = b.strip_suffix(b"\0").unwrap_or(&b);
                    self.cmdline = (!b.is_empty()).then(|| {
                        b.split(|c| *c == 0)
                            .map(|a| String::from_utf8_lossy(a).into_owned())
                            .collect()
                    });
                    self.mask |= SD_BUS_CREDS_CMDLINE;
                }
                Err(e) if errno_is_privilege(e) => (),
                Err(e) => return Err(e),
            }
        }

        if missing & CGROUP_DERIVED != 0 {
            if self.cgroup.is_none() {
                match cg_pid_get_path(pid) {
                    Ok(p) => self.cgroup = Some(p),
                    Err(e) if errno_is_privilege(e) => (),
                    Err(e) => return Err(e),
                }
            }
            self.cgroup_root = cg_get_root_path()?;
            if self.cgroup.is_some() {
                self.mask |= missing & CGROUP_DERIVED;
            }
        }

        let audit = |r: Result<u32>| match r {
            Ok(id) => Ok(Some(Some(id))),
            // None was assigned.
            Err(Errno::ENODATA) => Ok(Some(None)),
            Err(Errno::EOPNOTSUPP | Errno::ENOENT | Errno::EPERM | Errno::EACCES) => Ok(None),
            Err(e) => Err(e),
        };
        if missing & SD_BUS_CREDS_AUDIT_SESSION_ID != 0
            && let Some(id) = audit(audit_session_from_pid(pidref))?
        {
            self.audit_session_id = id;
            self.mask |= SD_BUS_CREDS_AUDIT_SESSION_ID;
        }
        if missing & SD_BUS_CREDS_AUDIT_LOGIN_UID != 0
            && let Some(uid) = audit(audit_loginuid_from_pid(pidref))?
        {
            self.audit_login_uid = uid;
            self.mask |= SD_BUS_CREDS_AUDIT_LOGIN_UID;
        }

        if missing & SD_BUS_CREDS_TTY != 0 {
            match get_ctty(pid) {
                Ok((_, tty)) => {
                    self.tty = Some(tty);
                    self.mask |= SD_BUS_CREDS_TTY;
                }
                // It has none.
                Err(Errno::ENXIO) => self.mask |= SD_BUS_CREDS_TTY,
                Err(Errno::EPERM | Errno::EACCES | Errno::ENOENT | Errno::ESRCH) => (),
                Err(e) => return Err(e),
            }
        }

        // Was all of that about the process we were asked for?
        pidref_verify(pidref)?;

        self.augmented = missing & self.mask;
        Ok(())
    }

    fn parse_status(&mut self, missing: u64, status: &str) -> Result {
        for l in status.lines() {
            let Some((key, value)) = l.split_once(':') else {
                continue;
            };
            let value = value.trim_ascii();
            let numbers = || -> Result<Vec<u32>> {
                value
                    .split_ascii_whitespace()
                    .map(|n| n.parse().ok().ok_or(Errno::EIO))
                    .collect()
            };
            let four_numbers = || <[u32; 4]>::try_from(numbers()?).ok().ok_or(Errno::EIO);
            let caps = || u64::from_str_radix(value, 16).ok().ok_or(Errno::EINVAL);

            match key {
                "PPid" if missing & SD_BUS_CREDS_PPID != 0 => {
                    // That of PID 1 is 0, which parse_pid() does not accept.
                    self.ppid = if value == "0" { 0 } else { parse_pid(value)? };
                    self.mask |= SD_BUS_CREDS_PPID;
                }
                "Uid" => {
                    let [r, e, s, f] = four_numbers()?;
                    for (bit, field, v) in [
                        (SD_BUS_CREDS_UID, &mut self.uid, r),
                        (SD_BUS_CREDS_EUID, &mut self.euid, e),
                        (SD_BUS_CREDS_SUID, &mut self.suid, s),
                        (SD_BUS_CREDS_FSUID, &mut self.fsuid, f),
                    ] {
                        if missing & bit != 0 {
                            *field = v;
                            self.mask |= bit;
                        }
                    }
                }
                "Gid" => {
                    let [r, e, s, f] = four_numbers()?;
                    for (bit, field, v) in [
                        (SD_BUS_CREDS_GID, &mut self.gid, r),
                        (SD_BUS_CREDS_EGID, &mut self.egid, e),
                        (SD_BUS_CREDS_SGID, &mut self.sgid, s),
                        (SD_BUS_CREDS_FSGID, &mut self.fsgid, f),
                    ] {
                        if missing & bit != 0 {
                            *field = v;
                            self.mask |= bit;
                        }
                    }
                }
                "Groups" if missing & SD_BUS_CREDS_SUPPLEMENTARY_GIDS != 0 => {
                    self.supplementary_gids = numbers()?;
                    self.mask |= SD_BUS_CREDS_SUPPLEMENTARY_GIDS;
                }
                "CapInh" if missing & SD_BUS_CREDS_INHERITABLE_CAPS != 0 => {
                    self.capability[0] = caps()?;
                    self.mask |= SD_BUS_CREDS_INHERITABLE_CAPS;
                }
                "CapPrm" if missing & SD_BUS_CREDS_PERMITTED_CAPS != 0 => {
                    self.capability[1] = caps()?;
                    self.mask |= SD_BUS_CREDS_PERMITTED_CAPS;
                }
                "CapEff" if missing & SD_BUS_CREDS_EFFECTIVE_CAPS != 0 => {
                    self.capability[2] = caps()?;
                    self.mask |= SD_BUS_CREDS_EFFECTIVE_CAPS;
                }
                "CapBnd" if missing & SD_BUS_CREDS_BOUNDING_CAPS != 0 => {
                    self.capability[3] = caps()?;
                    self.mask |= SD_BUS_CREDS_BOUNDING_CAPS;
                }
                _ => (),
            }
        }
        Ok(())
    }
}

/// The owner of the user session or manager we are part of.
pub(crate) fn cgroup_owner_uid_of_self() -> Option<u32> {
    let c = Creds::new_from_pid(0, SD_BUS_CREDS_OWNER_UID).ok()?;
    c.owner_uid().ok()
}

pub(crate) fn getuid() -> libc::uid_t {
    // SAFETY: getuid() cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-bus-creds.c
    #[test]
    fn own_process() {
        let c = Creds::new_from_pid(0, SD_BUS_CREDS_ALL).unwrap();
        assert_eq!(c.pid(), Ok(std::process::id() as i32));
        assert_eq!(c.uid(), Ok(getuid()));
        assert!(c.comm().is_ok());
        assert!(c.cmdline().is_ok_and(|l| !l.is_empty()));
        assert!(c.exe().is_ok());
        assert!(c.has_effective_cap(63).is_ok_and(|b| !b));
        assert_eq!(c.unique_name(), Err(Errno::ENODATA));
        assert_eq!(
            Creds::new_from_pid(0, u64::MAX >> 1).err(),
            Some(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            Creds::new_from_pid(i32::MAX, SD_BUS_CREDS_ALL).err(),
            Some(Errno::ESRCH)
        );

        let init = Creds::new_from_pid(1, SD_BUS_CREDS_ALL).unwrap();
        assert_eq!(init.ppid(), Err(Errno::ENXIO));
    }
}
