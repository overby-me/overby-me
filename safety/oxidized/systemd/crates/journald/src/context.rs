//! `src/journal/journald-context.c`: a cache of what is known about clients, which are identified by their PID.
//!
//! Reading metadata from /proc is expensive, hence it is cached. It may be out of date by the time a message is
//! stored, but it might be anyway, since /proc is read some time after the message was sent.
//!
//! Entries that somebody holds a reference to are kept: streams have one as long as they are connected. The
//! others go when there are too many. Those older than 5 s are never used, a sad attempt to deal with the reuse of
//! PIDs. Those older than 1 s are refreshed: what cannot be read again keeps its old value.
//!
//! Entries are shared by all transports. So a stream that is connected also helps to find out which service a
//! datagram belongs to, whose sender may have exited already.

use std::collections::{BTreeSet, HashMap};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::sync::OnceLock;

use libc::{gid_t, pid_t, uid_t};
use sd_basic::audit_util::{
    AUDIT_SESSION_INVALID, audit_loginuid_from_pid, audit_session_from_pid,
};
use sd_basic::capability_util::{CapabilityQuintet, pidref_get_capability};
use sd_basic::cgroup_util::*;
use sd_basic::env_util::sc_arg_max;
use sd_basic::errno::errno_of;
use sd_basic::fs_util::readlink_malloc;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::{LOG_WARNING, log_level_from_string, log_pri};
use sd_basic::parse_util::{safe_atou, safe_atou64};
use sd_basic::path_util::empty_or_root;
use sd_basic::pidref::PidRef;
use sd_basic::process_util::*;
use sd_basic::procfs_util::procfs_memory_get;
use sd_basic::selinux_util::mac_selinux_use;
use sd_basic::special::SPECIAL_INIT_SCOPE;
use sd_basic::time::{NSEC_INFINITY, NSEC_PER_SEC, Nsec, USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, gid_is_valid, uid_is_valid};
use sd_basic::{Errno, Result, log_warning_errno};
use sd_journal::journal_file::journal_field_valid;
use sd_journal::log_ratelimit_full_errno;
use sd_journal::pcre2_util::Pattern;

use crate::client::client_context_read_log_filter_patterns;
use crate::manager::Manager;

const REFRESH_USEC: Usec = USEC_PER_SEC;
/// Older data is flushed out.
const MAX_USEC: Usec = 5 * USEC_PER_SEC;

/// If enough streams pin entries this may be exceeded. The number of streams is limited itself.
const CACHE_MAX_FALLBACK: usize = 128;
const CACHE_MAX_MAX: usize = 16 * 1024;
const CACHE_MAX_MIN: usize = 64;

#[derive(Debug)]
pub struct ClientContext {
    pub n_ref: u32,
    /// `USEC_INFINITY` if there is no data yet
    timestamp: Usec,
    in_lru: bool,

    pub pid: pid_t,
    pub uid: uid_t,
    pub gid: gid_t,

    pub comm: Option<String>,
    pub exe: Option<Vec<u8>>,
    pub cmdline: Option<String>,
    pub capability_quintet: CapabilityQuintet,

    pub auditid: u32,
    pub loginuid: uid_t,

    pub cgroup: Option<String>,
    pub session: Option<String>,
    pub owner_uid: uid_t,

    pub unit: Option<String>,
    pub user_unit: Option<String>,

    pub slice: Option<String>,
    pub user_slice: Option<String>,

    pub invocation_id: Id128,

    pub label: Option<String>,

    log_level_max: i32,

    pub extra_fields: Vec<Vec<u8>>,
    extra_fields_mtime: Nsec,

    pub log_ratelimit_interval: Usec,
    pub log_ratelimit_burst: u32,
    log_ratelimit_interval_from_unit: bool,
    log_ratelimit_burst_from_unit: bool,

    pub log_filter_allowed_patterns: Vec<Pattern>,
    pub log_filter_denied_patterns: Vec<Pattern>,
}

/// The entries by PID, which is what the rest of the program refers to them with.
#[derive(Default)]
pub struct ClientContexts {
    by_pid: HashMap<pid_t, ClientContext>,
    /// Those without references, the oldest first
    lru: BTreeSet<(Usec, pid_t)>,
    last_cache_pid_flush: Usec,
}

impl ClientContexts {
    pub fn get(&self, pid: pid_t) -> Option<&ClientContext> {
        self.by_pid.get(&pid)
    }

    fn put_lru(&mut self, pid: pid_t) {
        if let Some(c) = self.by_pid.get_mut(&pid) {
            c.in_lru = true;
            self.lru.insert((c.timestamp, pid));
        }
    }

    fn remove_lru(&mut self, pid: pid_t) {
        if let Some(c) = self.by_pid.get_mut(&pid) {
            c.in_lru = false;
            self.lru.remove(&(c.timestamp, pid));
        }
    }
}

/// How many entries to keep: an eighth of the memory if all of them had command lines of the maximum length,
/// which usually makes 64 per GB.
fn cache_max() -> usize {
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| match procfs_memory_get() {
        Ok((mem_total, _)) => {
            ((mem_total / 8 / sc_arg_max() as u64) as usize).clamp(CACHE_MAX_MIN, CACHE_MAX_MAX)
        }
        Err(e) => {
            log_warning_errno!(e, "Cannot query /proc/meminfo for MemTotal");
            CACHE_MAX_FALLBACK
        }
    })
}

impl ClientContext {
    fn new(pid: pid_t, ratelimit_interval: Usec, ratelimit_burst: u32) -> Self {
        Self {
            n_ref: 0,
            timestamp: USEC_INFINITY,
            in_lru: false,
            pid,
            uid: UID_INVALID,
            gid: GID_INVALID,
            comm: None,
            exe: None,
            cmdline: None,
            capability_quintet: CapabilityQuintet::NULL,
            auditid: AUDIT_SESSION_INVALID,
            loginuid: UID_INVALID,
            cgroup: None,
            session: None,
            owner_uid: UID_INVALID,
            unit: None,
            user_unit: None,
            slice: None,
            user_slice: None,
            invocation_id: Id128::NULL,
            label: None,
            log_level_max: -1,
            extra_fields: Vec::new(),
            extra_fields_mtime: NSEC_INFINITY,
            log_ratelimit_interval: ratelimit_interval,
            log_ratelimit_burst: ratelimit_burst,
            log_ratelimit_interval_from_unit: false,
            log_ratelimit_burst_from_unit: false,
            log_filter_allowed_patterns: Vec::new(),
            log_filter_denied_patterns: Vec::new(),
        }
    }

    /// Forgets everything but the references and the place in the LRU, whose key is the caller's business.
    fn reset(&mut self, ratelimit_interval: Usec, ratelimit_burst: u32) {
        *self = Self {
            n_ref: self.n_ref,
            in_lru: self.in_lru,
            ..Self::new(self.pid, ratelimit_interval, ratelimit_burst)
        };
    }

    fn read_uid_gid(&mut self, ucred: Option<&libc::ucred>) {
        // What came with the message is always the most accurate.
        match ucred {
            Some(u) if uid_is_valid(u.uid) => self.uid = u.uid,
            _ => {
                if let Ok(uid) = pid_get_uid(self.pid) {
                    self.uid = uid;
                }
            }
        }
        match ucred {
            Some(u) if gid_is_valid(u.gid) => self.gid = u.gid,
            _ => {
                if let Ok(gid) = get_process_gid(self.pid) {
                    self.gid = gid;
                }
            }
        }
    }

    fn read_basic(&mut self) {
        if let Ok(t) = pid_get_comm(self.pid) {
            self.comm = Some(t);
        }

        match get_process_exe(self.pid) {
            Ok(t) => self.exe = Some(t.into_bytes()),
            // A path that is not UTF-8
            Err(Errno::EILSEQ) => {
                if let Ok(t) = std::fs::read_link(procfs_file(self.pid, "exe")) {
                    let mut t = t.into_os_string().into_vec();
                    if t.ends_with(b" (deleted)") {
                        t.truncate(t.len() - 10);
                    }
                    self.exe = Some(t);
                }
            }
            Err(_) => {}
        }

        if let Ok(t) = pid_get_cmdline(self.pid, None, ProcessCmdlineFlags::QUOTE) {
            self.cmdline = Some(t);
        }

        if let Ok(q) = pidref_get_capability(&PidRef::from_pid(self.pid)) {
            self.capability_quintet = q;
        }
    }

    fn read_label(&mut self, label: Option<&str>) {
        if !mac_selinux_use() {
            return;
        }
        if let Some(label) = label {
            self.label = Some(label.to_owned());
        } else if let Ok(mut con) = std::fs::read_to_string(procfs_file(self.pid, "attr/current")) {
            con.truncate(con.trim_end_matches(['\0', '\n']).len());
            if !con.is_empty() {
                self.label = Some(con);
            }
        }
    }

    fn read_cgroup(&mut self, cgroup_root: Option<&str>, unit_id: Option<&str>) -> Result {
        let r = cg_pid_get_path_shifted(self.pid, cgroup_root);
        let t = match r {
            Ok(t) if !empty_or_root(Some(&t)) => t,
            // The process may have exited by now, e.g. before the stream it opened was looked at.
            r => {
                if let Some(unit_id) = unit_id.filter(|_| self.unit.is_none()) {
                    self.unit = Some(unit_id.to_owned());
                    return Ok(());
                }
                return r.map(drop);
            }
        };

        let _ = client_context_read_log_filter_patterns(self, &t);

        if self.cgroup.as_ref() == Some(&t) {
            return Ok(());
        }

        self.session = cg_path_get_session(&t).ok();
        self.owner_uid = cg_path_get_owner_uid(&t).unwrap_or(UID_INVALID);
        self.unit = cg_path_get_unit(&t).ok();
        self.user_unit = cg_path_get_user_unit(&t).ok();
        self.slice = cg_path_get_slice(&t).ok();
        self.user_slice = cg_path_get_user_slice(&t).ok();
        self.cgroup = Some(t);
        Ok(())
    }

    /// PID 1 keeps the ID in a symlink per unit, and user managers do the same in the directory of the user.
    fn read_invocation_id(&mut self) -> Result {
        let Some(unit) = &self.unit else {
            return Ok(());
        };
        let p = match &self.user_unit {
            Some(user_unit) => format!(
                "/run/user/{}/systemd/units/invocation:{user_unit}",
                self.owner_uid
            ),
            None => format!("/run/systemd/units/invocation:{unit}"),
        };
        self.invocation_id = sd_id128_from_string(&readlink_malloc(&p)?)?;
        Ok(())
    }

    /// What PID 1 says about the unit, `None` without a unit.
    fn unit_property(&self, name: &str) -> Result<Option<String>> {
        let Some(unit) = &self.unit else {
            return Ok(None);
        };
        readlink_malloc(&format!("/run/systemd/units/{name}:{unit}")).map(Some)
    }

    fn read_log_level_max(&mut self) -> Result {
        if let Some(value) = self.unit_property("log-level-max")? {
            self.log_level_max = log_level_from_string(&value).ok_or(Errno::EINVAL)?;
        }
        Ok(())
    }

    fn read_extra_fields(&mut self) -> Result {
        let Some(unit) = &self.unit else {
            return Ok(());
        };
        let p = format!("/run/systemd/units/log-extra-fields:{unit}");
        let mtime =
            |st: &std::fs::Metadata| st.mtime() as u64 * NSEC_PER_SEC + st.mtime_nsec() as u64;
        let missing_is_ok = |e: std::io::Error| match errno_of(&e) {
            Errno::ENOENT => Ok(()),
            e => Err(e),
        };

        if self.extra_fields_mtime != NSEC_INFINITY {
            match std::fs::metadata(&p) {
                Ok(st) if mtime(&st) == self.extra_fields_mtime => return Ok(()),
                Ok(_) => {}
                Err(e) => return missing_is_ok(e),
            }
        }

        let mut f = match std::fs::File::open(&p) {
            Ok(f) => f,
            Err(e) => return missing_is_ok(e),
        };
        // The file might have been replaced since: this is the time that belongs to what is read.
        let st = f.metadata().map_err(|e| errno_of(&e))?;
        let mut data = Vec::new();
        std::io::copy(&mut f, &mut data).map_err(|e| errno_of(&e))?;

        self.extra_fields = parse_extra_fields(&data)?;
        self.extra_fields_mtime = mtime(&st);
        Ok(())
    }

    fn read_log_ratelimit_interval(&mut self) -> Result {
        if let Some(value) = self.unit_property("log-rate-limit-interval")? {
            self.log_ratelimit_interval = safe_atou64(&value)?;
            self.log_ratelimit_interval_from_unit = true;
        }
        Ok(())
    }

    fn read_log_ratelimit_burst(&mut self) -> Result {
        if let Some(value) = self.unit_property("log-rate-limit-burst")? {
            self.log_ratelimit_burst = safe_atou(&value)?;
            self.log_ratelimit_burst_from_unit = true;
        }
        Ok(())
    }
}

/// Each field has its length in front, as 64 bit little endian number.
fn parse_extra_fields(mut q: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut fields = Vec::new();
    while !q.is_empty() {
        let (v, rest) = q.split_first_chunk::<8>().ok_or(Errno::EBADMSG)?;
        let v = usize::try_from(u64::from_le_bytes(*v))
            .ok()
            .ok_or(Errno::EBADMSG)?;
        if v < 2 {
            return Err(Errno::EBADMSG);
        }
        let (field, rest) = rest.split_at_checked(v).ok_or(Errno::EBADMSG)?;
        let eq = field
            .iter()
            .position(|c| *c == b'=')
            .ok_or(Errno::EBADMSG)?;
        if !journal_field_valid(&field[..eq], false) {
            return Err(Errno::EBADMSG);
        }
        fields.push(field.to_vec());
        q = rest;
    }
    Ok(fields)
}

/// `client_context_test_priority()`: whether `LogLevelMax=` of the unit lets this through.
pub fn client_context_test_priority(c: Option<&ClientContext>, priority: i32) -> bool {
    c.is_none_or(|c| c.log_level_max < 0 || log_pri(priority) <= c.log_level_max)
}

fn client_context_free(m: &mut Manager, pid: pid_t) {
    m.client_contexts.remove_lru(pid);
    m.client_contexts.by_pid.remove(&pid);
}

fn client_context_really_refresh(
    m: &mut Manager,
    pid: pid_t,
    ucred: Option<&libc::ucred>,
    label: Option<&str>,
    unit_id: Option<&str>,
    timestamp: Usec,
) {
    let timestamp = if timestamp == USEC_INFINITY {
        now(libc::CLOCK_MONOTONIC)
    } else {
        timestamp
    };
    let ClientContexts { by_pid, lru, .. } = &mut m.client_contexts;
    let Some(c) = by_pid.get_mut(&pid) else {
        return;
    };
    let old_key = (c.timestamp, pid);

    // On kernels without CLONE_INTO_CGROUP sd-executor logs a few messages while it still is in init.scope, and only
    // then moves to the cgroup of the unit and connects its stream. What is cached is about sd-executor then. If
    // it is about any other unit it stays: processes may well move elsewhere while they use an inherited stream.
    if unit_id.is_some_and(|u| u != SPECIAL_INIT_SCOPE)
        && c.unit.as_deref() == Some(SPECIAL_INIT_SCOPE)
    {
        c.reset(m.config.ratelimit_interval, m.config.ratelimit_burst);
    }

    c.read_uid_gid(ucred);
    c.read_basic();
    c.read_label(label);

    let pidref = PidRef::from_pid(pid);
    if let Ok(id) = audit_session_from_pid(&pidref) {
        c.auditid = id;
    }
    if let Ok(uid) = audit_loginuid_from_pid(&pidref) {
        c.loginuid = uid;
    }

    let _ = c.read_cgroup(m.cgroup_root.as_deref(), unit_id);
    let _ = c.read_invocation_id();
    let _ = c.read_log_level_max();
    let _ = c.read_extra_fields();
    let _ = c.read_log_ratelimit_interval();
    let _ = c.read_log_ratelimit_burst();

    c.timestamp = timestamp;

    if c.in_lru {
        lru.remove(&old_key);
        lru.insert((timestamp, pid));
    }
}

pub fn client_context_maybe_refresh(
    m: &mut Manager,
    pid: pid_t,
    ucred: Option<&libc::ucred>,
    label: Option<&str>,
    unit_id: Option<&str>,
    timestamp: Usec,
) {
    let timestamp = if timestamp == USEC_INFINITY {
        now(libc::CLOCK_MONOTONIC)
    } else {
        timestamp
    };
    let Some(c) = m.client_contexts.get(pid) else {
        return;
    };

    if c.timestamp == USEC_INFINITY {
        // No data so far
    } else if c.n_ref == 0 && c.timestamp + MAX_USEC < timestamp {
        // As long as somebody holds a reference reuse of the PID is unlikely.
        let in_lru = c.in_lru;
        m.client_contexts.remove_lru(pid);
        if let Some(c) = m.client_contexts.by_pid.get_mut(&pid) {
            c.reset(m.config.ratelimit_interval, m.config.ratelimit_burst);
        }
        if in_lru {
            m.client_contexts.put_lru(pid);
        }
    } else {
        // The last condition is about sd-executor, see above.
        let refresh = c.timestamp + REFRESH_USEC < timestamp
            || ucred.is_some_and(|u| uid_is_valid(u.uid) && c.uid != u.uid)
            || ucred.is_some_and(|u| gid_is_valid(u.gid) && c.gid != u.gid)
            || label.is_some_and(|l| c.label.as_deref() != Some(l))
            || (unit_id.is_some()
                && unit_id != c.unit.as_deref()
                && unit_id != c.user_unit.as_deref());
        if !refresh {
            return;
        }
    }
    client_context_really_refresh(m, pid, ucred, label, unit_id, timestamp);
}

pub fn manager_refresh_client_contexts_on_reload(
    m: &mut Manager,
    old_interval: Usec,
    old_burst: u32,
) {
    let (interval, burst) = (m.config.ratelimit_interval, m.config.ratelimit_burst);
    if interval == old_interval && burst == old_burst {
        return;
    }
    #[expect(clippy::iter_over_hash_type, reason = "each on its own, in any order")]
    for c in m.client_contexts.by_pid.values_mut() {
        if !c.log_ratelimit_interval_from_unit {
            c.log_ratelimit_interval = interval;
        }
        if !c.log_ratelimit_burst_from_unit {
            c.log_ratelimit_burst = burst;
        }
    }
}

fn client_context_try_shrink_to(m: &mut Manager, limit: usize) {
    // Entries of processes that are gone. This is slow, so not too often.
    let t = now(libc::CLOCK_MONOTONIC);
    if m.client_contexts.last_cache_pid_flush + MAX_USEC < t {
        let pids: Vec<pid_t> = m.client_contexts.lru.iter().map(|(_, pid)| *pid).collect();
        for pid in pids {
            if pid_is_unwaited(pid) == Ok(false) {
                client_context_free(m, pid);
            }
        }
        m.client_contexts.last_cache_pid_flush = t;
    }

    while m.client_contexts.by_pid.len() > limit {
        // What remains then is in use.
        let Some((_, pid)) = m.client_contexts.lru.pop_first() else {
            break;
        };
        client_context_free(m, pid);
    }
}

pub fn client_context_flush_regular(m: &mut Manager) {
    client_context_try_shrink_to(m, 0);
}

/// All references have to be dropped already, but our own two.
pub fn client_context_flush_all(m: &mut Manager) {
    for c in [m.my_context.take(), m.pid1_context.take()]
        .into_iter()
        .flatten()
    {
        client_context_release(m, c);
    }
    client_context_flush_regular(m);
    assert!(
        m.client_contexts.by_pid.is_empty(),
        "contexts are still referred to"
    );
}

fn client_context_get_internal(
    m: &mut Manager,
    pid: pid_t,
    ucred: Option<&libc::ucred>,
    label: Option<&str>,
    unit_id: Option<&str>,
    add_ref: bool,
) -> Result<pid_t> {
    if !pid_is_valid(pid) {
        return Err(Errno::EINVAL);
    }

    if m.client_contexts.get(pid).is_some() {
        if add_ref {
            m.client_contexts.remove_lru(pid);
            if let Some(c) = m.client_contexts.by_pid.get_mut(&pid) {
                c.n_ref += 1;
            }
        }
        client_context_maybe_refresh(m, pid, ucred, label, unit_id, USEC_INFINITY);
        return Ok(pid);
    }

    client_context_try_shrink_to(m, cache_max() - 1);

    let mut c = ClientContext::new(pid, m.config.ratelimit_interval, m.config.ratelimit_burst);
    c.n_ref = u32::from(add_ref);
    m.client_contexts.by_pid.insert(pid, c);
    if !add_ref {
        m.client_contexts.put_lru(pid);
    }

    client_context_really_refresh(m, pid, ucred, label, unit_id, USEC_INFINITY);
    Ok(pid)
}

/// The entry is there at least until the next one is asked for.
pub fn client_context_get(
    m: &mut Manager,
    pid: pid_t,
    ucred: Option<&libc::ucred>,
    label: Option<&str>,
    unit_id: Option<&str>,
) -> Result<pid_t> {
    client_context_get_internal(m, pid, ucred, label, unit_id, false)
}

/// The entry is there until [`client_context_release`].
pub fn client_context_acquire(
    m: &mut Manager,
    pid: pid_t,
    ucred: Option<&libc::ucred>,
    label: Option<&str>,
    unit_id: Option<&str>,
) -> Result<pid_t> {
    client_context_get_internal(m, pid, ucred, label, unit_id, true)
}

pub fn client_context_release(m: &mut Manager, pid: pid_t) {
    if let Some(c) = m.client_contexts.by_pid.get_mut(&pid) {
        assert!(
            c.n_ref > 0 && !c.in_lru,
            "released the context of {pid} once too often"
        );
        c.n_ref -= 1;
        if c.n_ref == 0 {
            m.client_contexts.put_lru(pid);
        }
    }
}

/// Our own entry is what messages of our own are sent with. The one of PID 1 is not of interest for namespaces, since
/// it only logs to the main instance.
pub fn client_context_acquire_default(m: &mut Manager) {
    if m.my_context.is_none() {
        let ucred = libc::ucred {
            pid: getpid_cached(),
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
        };
        m.my_context = client_context_acquire(m, ucred.pid, Some(&ucred), None, None)
            .inspect_err(|e| {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    *e,
                    "Failed to acquire our own context, ignoring"
                );
            })
            .ok();
    }

    if m.namespace.is_none() && m.pid1_context.is_none() {
        m.pid1_context = client_context_acquire(m, 1, None, None, None)
            .inspect_err(|e| {
                log_ratelimit_full_errno!(
                    LOG_WARNING,
                    *e,
                    "Failed to acquire PID1's context, ignoring"
                );
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_fields_have_lengths() {
        assert_eq!(
            parse_extra_fields(b"\x03\0\0\0\0\0\0\0A=b\x02\0\0\0\0\0\0\0C="),
            Ok(vec![b"A=b".into(), b"C=".into()])
        );
        assert_eq!(parse_extra_fields(b""), Ok(vec![]));
        for bad in [
            &b"\x03\0\0\0\0\0\0\0A="[..],
            b"\x03\0\0",
            b"\x03\0\0\0\0\0\0\0_=b",
            b"\xff\xff\xff\xff\xff\xff\xff\xffA=b",
        ] {
            assert_eq!(parse_extra_fields(bad), Err(Errno::EBADMSG));
        }
    }
}
