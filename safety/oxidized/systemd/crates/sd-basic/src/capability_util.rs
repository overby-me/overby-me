//! Also holds upstream's capability-list.c.

use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fileio::{
    WriteStringFileFlags, read_full_file_string, read_one_line_file, write_string_file,
};
use crate::parse_util::{safe_atoi, safe_atoux64};
use crate::pidref::{PidRef, pidref_is_remote, pidref_is_set, pidref_verify};
use crate::process_util::prctl_safe;
use crate::string_util::{first_word, strna};
use crate::{Errno, Result};
use std::sync::atomic::{AtomicU32, Ordering};

/// Marks a capability mask that was not configured.
pub const CAP_MASK_UNSET: u64 = u64::MAX;
pub const CAP_MASK_ALL: u64 = 0x7fff_ffff_ffff_ffff;
/// Capability 63 is unusable, since `CAP_MASK_UNSET` must stay distinct.
pub const CAP_LIMIT: u32 = 62;

macro_rules! capabilities {
    ($($name:ident = $id:literal,)*) => {
        $(pub const $name: u32 = $id;)*
        const CAPABILITY_NAMES: &[&str] = &[$(stringify!($name)),*];
    };
}

capabilities! {
    CAP_CHOWN = 0, CAP_DAC_OVERRIDE = 1, CAP_DAC_READ_SEARCH = 2, CAP_FOWNER = 3, CAP_FSETID = 4,
    CAP_KILL = 5, CAP_SETGID = 6, CAP_SETUID = 7, CAP_SETPCAP = 8, CAP_LINUX_IMMUTABLE = 9,
    CAP_NET_BIND_SERVICE = 10, CAP_NET_BROADCAST = 11, CAP_NET_ADMIN = 12, CAP_NET_RAW = 13,
    CAP_IPC_LOCK = 14, CAP_IPC_OWNER = 15, CAP_SYS_MODULE = 16, CAP_SYS_RAWIO = 17,
    CAP_SYS_CHROOT = 18, CAP_SYS_PTRACE = 19, CAP_SYS_PACCT = 20, CAP_SYS_ADMIN = 21,
    CAP_SYS_BOOT = 22, CAP_SYS_NICE = 23, CAP_SYS_RESOURCE = 24, CAP_SYS_TIME = 25,
    CAP_SYS_TTY_CONFIG = 26, CAP_MKNOD = 27, CAP_LEASE = 28, CAP_AUDIT_WRITE = 29,
    CAP_AUDIT_CONTROL = 30, CAP_SETFCAP = 31, CAP_MAC_OVERRIDE = 32, CAP_MAC_ADMIN = 33,
    CAP_SYSLOG = 34, CAP_WAKE_ALARM = 35, CAP_BLOCK_SUSPEND = 36, CAP_AUDIT_READ = 37,
    CAP_PERFMON = 38, CAP_BPF = 39, CAP_CHECKPOINT_RESTORE = 40,
}

/// The highest one we have a name for.
const CAP_LAST_CAP: u32 = CAPABILITY_NAMES.len() as u32 - 1;

/// Lower case like libcap formats them.
pub fn capability_to_name(id: u32) -> Option<String> {
    CAPABILITY_NAMES
        .get(id as usize)
        .map(|n| n.to_ascii_lowercase())
}

/// The name, or the number for capabilities we do not know. `None` beyond the limit.
pub fn capability_to_string(id: u32) -> Option<String> {
    (id <= CAP_LIMIT).then(|| capability_to_name(id).unwrap_or_else(|| format!("0x{id:x}")))
}

pub fn capability_from_name(name: &str) -> Result<u32> {
    if let Ok(i) = safe_atoi(name) {
        return u32::try_from(i)
            .ok()
            .filter(|i| *i <= CAP_LIMIT)
            .ok_or(Errno::EINVAL);
    }
    CAPABILITY_NAMES
        .iter()
        .position(|n| n.eq_ignore_ascii_case(name))
        .map(|i| i as u32)
        .ok_or(Errno::EINVAL)
}

pub fn capability_list_length() -> u32 {
    CAPABILITY_NAMES.len() as u32
}

pub fn capability_set_to_strv(set: u64) -> Vec<String> {
    (0..=cap_last_cap())
        .filter(|i| set >> i & 1 != 0)
        .filter_map(capability_to_string)
        .collect()
}

pub fn capability_set_to_string(set: u64) -> String {
    capability_set_to_strv(set).join(" ")
}

/// Whichever is shorter, the list or the inverted list with a `~` in front.
pub fn capability_set_to_string_negative(set: u64) -> String {
    let a = capability_set_to_string(set);
    let b = capability_set_to_string(!set & all_capabilities());
    if a.len() <= 1 + b.len() {
        a
    } else {
        format!("~{b}")
    }
}

/// The mask, and whether all words were known; unknown ones are ignored.
pub fn capability_set_from_string(s: &str) -> Result<(u64, bool)> {
    let mut val = 0;
    let mut good = true;
    let mut p = Some(s);
    while let Some(word) =
        extract_first_word(&mut p, None, ExtractFlags::UNQUOTE | ExtractFlags::RELAX)?
    {
        match capability_from_name(&word) {
            Ok(i) => val |= 1 << i,
            Err(e) => {
                log_debug_errno!(e, "Failed to parse capability '{word}', ignoring");
                good = false;
            }
        }
    }
    Ok((val, good))
}

/// Merges a capability list into `current`; `~` inverts, the empty string resets to unset.
/// `initial` is the value that means nothing was set yet. Returns false if there were unknown names.
pub fn parse_capability_set(s: &str, initial: u64, current: &mut u64) -> Result<bool> {
    if s.is_empty() {
        *current = CAP_MASK_UNSET;
        return Ok(true);
    }
    let (invert, s) = match s.strip_prefix('~') {
        Some(s) => (true, s),
        None => (false, s),
    };
    let (parsed, complete) = capability_set_from_string(s)?;
    if parsed == 0 || *current == initial {
        *current = if invert {
            all_capabilities() & !parsed
        } else {
            parsed
        };
    } else if invert {
        *current &= !parsed;
    } else {
        *current |= parsed;
    }
    Ok(complete)
}

/// Unset members are `CAP_MASK_UNSET`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityQuintet {
    pub effective: u64,
    pub bounding: u64,
    pub inheritable: u64,
    pub permitted: u64,
    pub ambient: u64,
}

impl Default for CapabilityQuintet {
    fn default() -> Self {
        Self::NULL
    }
}

impl CapabilityQuintet {
    pub const NULL: Self = Self {
        effective: CAP_MASK_UNSET,
        bounding: CAP_MASK_UNSET,
        inheritable: CAP_MASK_UNSET,
        permitted: CAP_MASK_UNSET,
        ambient: CAP_MASK_UNSET,
    };

    fn sets(&self) -> [u64; 5] {
        [
            self.effective,
            self.bounding,
            self.inheritable,
            self.permitted,
            self.ambient,
        ]
    }

    pub fn is_set(&self) -> bool {
        self.sets().iter().any(|v| *v != CAP_MASK_UNSET)
    }

    pub fn is_fully_set(&self) -> bool {
        self.sets().iter().all(|v| *v != CAP_MASK_UNSET)
    }
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

fn cap_header() -> CapHeader {
    CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: std::process::id() as i32,
    }
}

/// Bounding and ambient sets are left unset.
pub fn capability_get() -> Result<CapabilityQuintet> {
    let mut hdr = cap_header();
    let mut data = [CapData::default(); 2];
    // SAFETY: version 3 uses exactly two data elements.
    Errno::result(unsafe { libc::syscall(libc::SYS_capget, &raw mut hdr, data.as_mut_ptr()) })?;
    let join = |f: fn(&CapData) -> u32| u64::from(f(&data[0])) | u64::from(f(&data[1])) << 32;
    Ok(CapabilityQuintet {
        effective: join(|d| d.effective),
        inheritable: join(|d| d.inheritable),
        permitted: join(|d| d.permitted),
        ..CapabilityQuintet::NULL
    })
}

fn capability_apply(q: &CapabilityQuintet) -> Result {
    let mut hdr = cap_header();
    let half = |shift: u32| CapData {
        effective: (q.effective >> shift) as u32,
        permitted: (q.permitted >> shift) as u32,
        inheritable: (q.inheritable >> shift) as u32,
    };
    let data = [half(0), half(32)];
    // SAFETY: version 3 uses exactly two data elements.
    Errno::result(unsafe { libc::syscall(libc::SYS_capset, &raw mut hdr, data.as_ptr()) }).map(drop)
}

/// The highest capability the running kernel knows.
pub fn cap_last_cap() -> u32 {
    static SAVED: AtomicU32 = AtomicU32::new(u32::MAX);
    let c = SAVED.load(Ordering::Relaxed);
    if c != u32::MAX {
        return c;
    }
    let from_proc = read_one_line_file("/proc/sys/kernel/cap_last_cap")
        .and_then(|s| crate::parse_util::safe_atou(&s));
    let c = from_proc.map(|c| c.min(CAP_LIMIT)).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to read kernel.cap_last_cap sysctl, ignoring");
        let known = |i: u32| prctl_safe(libc::PR_CAPBSET_READ, i.into(), 0, 0, 0).is_ok();
        let mut p = CAP_LAST_CAP;
        if known(p) {
            while p < CAP_LIMIT && known(p + 1) {
                p += 1;
            }
        } else {
            while p > 0 && !known(p) {
                p -= 1;
            }
        }
        p
    });
    SAVED.store(c, Ordering::Relaxed);
    c
}

pub fn all_capabilities() -> u64 {
    u64::MAX >> (63 - cap_last_cap())
}

pub fn cap_test_all(caps: u64) -> bool {
    caps & all_capabilities() == all_capabilities()
}

pub fn have_effective_cap(cap: u32) -> Result<bool> {
    Ok(capability_get()?.effective >> cap & 1 != 0)
}

pub fn have_inheritable_cap(cap: u32) -> Result<bool> {
    Ok(capability_get()?.inheritable >> cap & 1 != 0)
}

/// Capabilities missing from the bounding set are left out silently.
pub fn capability_ambient_set_apply(mut set: u64, also_inherit: bool) -> Result {
    for i in 0..=cap_last_cap() {
        if set >> i & 1 != 0 && prctl_safe(libc::PR_CAPBSET_READ, i.into(), 0, 0, 0)? != 1 {
            log_debug!(
                "Ambient capability {} requested but missing from bounding set, suppressing automatically.",
                strna(capability_to_name(i).as_deref())
            );
            set &= !(1 << i);
        }
    }
    if also_inherit {
        let mut q = capability_get()?;
        q.inheritable = set;
        capability_apply(&q)?;
    }
    let ambient =
        |op: libc::c_int, i: u32| prctl_safe(libc::PR_CAP_AMBIENT, op as u64, i.into(), 0, 0);
    for i in 0..=cap_last_cap() {
        if set >> i & 1 != 0 {
            ambient(libc::PR_CAP_AMBIENT_RAISE, i)?;
        } else if ambient(libc::PR_CAP_AMBIENT_IS_SET, i)? > 0 {
            ambient(libc::PR_CAP_AMBIENT_LOWER, i)?;
        }
    }
    Ok(())
}

/// Whether we have `CAP_SETPCAP` in the effective set now.
pub fn capability_gain_cap_setpcap() -> Result<bool> {
    let mut q = capability_get()?;
    if q.effective >> CAP_SETPCAP & 1 != 0 {
        return Ok(true);
    }
    q.effective |= 1 << CAP_SETPCAP;
    match capability_apply(&q) {
        Ok(()) => Ok(true),
        // We fail later, when it comes to dropping capabilities.
        Err(e) => {
            log_debug_errno!(e, "Can't acquire effective CAP_SETPCAP bit, ignoring");
            Ok(false)
        }
    }
}

/// With `right_now` the capabilities vanish from the effective and permitted sets too, otherwise
/// only with the next exec.
pub fn capability_bounding_set_drop(keep: u64, right_now: bool) -> Result {
    // PID 1 lacks CAP_SETPCAP in the effective set by default, the kernel drops it for init.
    let mut q = capability_get()?;
    let saved = q;
    capability_gain_cap_setpcap()?;

    let mut result = Ok(());
    for i in 0..=cap_last_cap() {
        if keep >> i & 1 != 0 {
            continue;
        }
        if let Err(e) = prctl_safe(libc::PR_CAPBSET_DROP, i.into(), 0, 0, 0)
            && prctl_safe(libc::PR_CAPBSET_READ, i.into(), 0, 0, 0) != Ok(0)
        {
            result = Err(e);
            break;
        }
        q.inheritable &= !(1 << i);
        if right_now {
            q.effective &= !(1 << i);
            q.permitted &= !(1 << i);
        }
    }
    if let Err(e) = capability_apply(&q)
        && q != saved
    {
        return Err(e);
    }
    result
}

fn drop_from_file(path: &str, keep: u64) -> Result {
    let p = read_one_line_file(path)?;
    let mut words = p.split_ascii_whitespace().map(|w| w.parse::<u32>());
    let (Some(Ok(lo)), Some(Ok(hi))) = (words.next(), words.next()) else {
        return Err(Errno::EIO);
    };
    let current = u64::from(lo) | u64::from(hi) << 32;
    let after = current & keep;
    if current == after {
        return Ok(());
    }
    write_string_file(
        path,
        &format!("{} {}", after as u32, after >> 32),
        WriteStringFileFlags::empty(),
    )
}

pub fn capability_bounding_set_drop_usermode(keep: u64) -> Result {
    drop_from_file("/proc/sys/kernel/usermodehelper/inheritable", keep)?;
    drop_from_file("/proc/sys/kernel/usermodehelper/bset", keep)
}

/// Changes the user of the calling process, keeping only the given capabilities.
pub fn drop_privileges(uid: libc::uid_t, gid: libc::gid_t, keep_capabilities: u64) -> Result {
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::setresgid(gid, gid, gid) })
        .map_err(|e| log_error_errno!(e, "Failed to change group ID"))?;
    crate::user_util::maybe_setgroups(&[])
        .map_err(|e| log_error_errno!(e, "Failed to drop auxiliary groups list"))?;
    // Without the permitted set we could not drop anything from the bounding set below.
    prctl_safe(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to enable keep capabilities flag"))?;
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::setresuid(uid, uid, uid) })
        .map_err(|e| log_error_errno!(e, "Failed to change user ID"))?;
    prctl_safe(libc::PR_SET_KEEPCAPS, 0, 0, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to disable keep capabilities flag"))?;
    capability_bounding_set_drop(keep_capabilities, true)
        .map_err(|e| log_error_errno!(e, "Failed to drop capabilities"))?;
    if keep_capabilities != 0 {
        capability_apply(&CapabilityQuintet {
            effective: keep_capabilities,
            permitted: keep_capabilities,
            inheritable: 0,
            ..CapabilityQuintet::NULL
        })
        .map_err(|e| log_error_errno!(e, "Failed to increase capabilities"))?;
    }
    Ok(())
}

fn change_capability(cap: u32, enable: bool) -> Result {
    let mut q = capability_get()?;
    for set in [&mut q.effective, &mut q.permitted, &mut q.inheritable] {
        if enable {
            *set |= 1 << cap;
        } else {
            *set &= !(1 << cap);
        }
    }
    capability_apply(&q)
}

pub fn drop_capability(cap: u32) -> Result {
    change_capability(cap, false)
}

pub fn keep_capability(cap: u32) -> Result {
    change_capability(cap, true)
}

/// Removes what the bounding set does not allow; true if that was anything.
pub fn capability_quintet_mangle(q: &mut CapabilityQuintet) -> bool {
    let combined = q.sets().iter().fold(0, |a, b| a | b);
    let mut drop = 0;
    for i in 0..=cap_last_cap() {
        if combined >> i & 1 != 0
            && prctl_safe(libc::PR_CAPBSET_READ, i.into(), 0, 0, 0).unwrap_or(0) <= 0
        {
            drop |= 1 << i;
            log_debug!(
                "Dropping capability not in the current bounding set: {}",
                strna(capability_to_name(i).as_deref())
            );
        }
    }
    for set in [
        &mut q.effective,
        &mut q.bounding,
        &mut q.inheritable,
        &mut q.permitted,
        &mut q.ambient,
    ] {
        *set &= !drop;
    }
    drop != 0
}

pub fn capability_quintet_enforce(q: &CapabilityQuintet) -> Result {
    let unset = |v: u64| v == CAP_MASK_UNSET;
    let lacks = |have: u64, want: u64| have & want != want;
    let mut c = capability_get()?;
    let mut modified = false;

    if !unset(q.ambient) {
        // The ambient set can only hold what is inheritable and permitted.
        if lacks(c.permitted, q.ambient) || lacks(c.inheritable, q.ambient) {
            c.permitted |= q.ambient;
            c.inheritable |= q.ambient;
            capability_apply(&c)?;
        }
        capability_ambient_set_apply(q.ambient, false)?;
    }

    if (!unset(q.inheritable) || !unset(q.permitted) || !unset(q.effective))
        && (lacks(c.effective, q.effective)
            || lacks(c.permitted, q.permitted)
            || lacks(c.inheritable, q.inheritable))
    {
        c.effective |= q.effective;
        c.permitted |= q.permitted;
        c.inheritable |= q.inheritable;

        // Changing the bounding set needs CAP_SETPCAP a bit longer.
        let setpcap = 1u64 << CAP_SETPCAP;
        if !unset(q.bounding) && (lacks(c.effective, setpcap) || lacks(c.permitted, setpcap)) {
            let tmp = c;
            c.effective |= setpcap;
            c.permitted |= setpcap;
            modified = true;
            capability_apply(&tmp)?;
        } else {
            capability_apply(&c)?;
        }
    }

    if !unset(q.bounding) {
        capability_bounding_set_drop(q.bounding, false)?;
    }
    if modified {
        capability_apply(&c)?;
    }
    Ok(())
}

pub fn capability_get_ambient() -> Result<u64> {
    let mut a = 0;
    for i in 0..=cap_last_cap() {
        if prctl_safe(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_IS_SET as u64,
            i.into(),
            0,
            0,
        )? > 0
        {
            a |= 1 << i;
        }
    }
    Ok(a)
}

pub fn pidref_get_capability(pidref: &PidRef) -> Result<CapabilityQuintet> {
    if !pidref_is_set(pidref) {
        return Err(Errno::ESRCH);
    }
    if pidref_is_remote(pidref) {
        return Err(Errno::EREMOTE);
    }
    let status = read_full_file_string(&format!("/proc/{}/status", pidref.pid)).map_err(|e| {
        if e == Errno::ENOENT && crate::stat_util::proc_mounted() == Ok(false) {
            Errno::ENOSYS
        } else {
            e
        }
    })?;

    let mut q = CapabilityQuintet::NULL;
    for line in status.lines() {
        for (field, v) in [
            ("CapBnd:", &mut q.bounding),
            ("CapInh:", &mut q.inheritable),
            ("CapPrm:", &mut q.permitted),
            ("CapEff:", &mut q.effective),
            ("CapAmb:", &mut q.ambient),
        ] {
            let Some(p) = first_word(line, field) else {
                continue;
            };
            if *v != CAP_MASK_UNSET {
                return Err(Errno::EBADMSG);
            }
            *v = safe_atoux64(p)?;
            if *v == CAP_MASK_UNSET {
                return Err(Errno::EBADMSG);
            }
        }
    }
    if !q.is_fully_set() {
        return Err(Errno::EBADMSG);
    }
    pidref_verify(pidref)?;
    Ok(q)
}

#[cfg(test)]
#[path = "tests/capability_util.rs"]
mod tests;
