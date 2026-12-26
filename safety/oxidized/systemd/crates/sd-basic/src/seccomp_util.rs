//! System call filters. What upstream has libseccomp do is in [`crate::seccomp_bpf`] and
//! [`crate::syscall_list`].

use crate::af_list::af_max;
use crate::env_util::{getenv_bool, secure_getenv_bool};
use crate::errno::errno_to_name;
use crate::log::{LOG_DEBUG, LOG_WARNING, SyntaxLocation, log_enabled};
use crate::namespace_util::NAMESPACE_INFO;
use crate::nsflags::{NAMESPACE_FLAGS_ALL, namespace_flags_to_string};
use crate::parse_util::parse_errno;
use crate::process_util::prctl_safe;
use crate::{Errno, Result};
use Compare::{Eq, Gt, Le, Lt, MaskedEq, Ne};
use indexmap::{IndexMap, IndexSet};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

pub use crate::seccomp_bpf::*;
pub use crate::syscall_filter_sets::{SYSCALL_FILTER_SETS, SyscallFilterSet};
pub use crate::syscall_list::*;

/// In the place of an error number: kill the process.
pub const SECCOMP_ERROR_NUMBER_KILL: i32 = i32::MAX - 1;

/// `PERSONALITY_INVALID`
const PERSONALITY_INVALID: u64 = 0xffff_ffff;

/// System call numbers, see [`seccomp_syscall_resolve_name`], and the error for each, or -1 for the
/// default action.
pub type SyscallFilter = IndexMap<i32, i32>;

pub fn seccomp_arch_to_string(c: u32) -> Option<&'static str> {
    ARCH_NAMES.iter().find(|a| a.1 == c).map(|a| a.0)
}

pub fn seccomp_arch_from_string(n: &str) -> Result<u32> {
    ARCH_NAMES
        .iter()
        .find(|a| a.0 == n)
        .map(|a| a.1)
        .ok_or(Errno::EINVAL)
}

/// The names of `ConditionArchitecture=`, and those of ABIs that are not architectures.
const ARCH_NAMES: &[(&str, u32)] = &[
    ("native", SCMP_ARCH_NATIVE),
    ("x86", SCMP_ARCH_X86),
    ("x86-64", SCMP_ARCH_X86_64),
    ("x32", SCMP_ARCH_X32),
    ("arm", SCMP_ARCH_ARM),
    ("arm64", SCMP_ARCH_AARCH64),
    ("loongarch64", SCMP_ARCH_LOONGARCH64),
    ("mips", SCMP_ARCH_MIPS),
    ("mips64", SCMP_ARCH_MIPS64),
    ("mips64-n32", SCMP_ARCH_MIPS64N32),
    ("mips-le", SCMP_ARCH_MIPSEL),
    ("mips64-le", SCMP_ARCH_MIPSEL64),
    ("mips64-le-n32", SCMP_ARCH_MIPSEL64N32),
    ("parisc", SCMP_ARCH_PARISC),
    ("parisc64", SCMP_ARCH_PARISC64),
    ("ppc", SCMP_ARCH_PPC),
    ("ppc64", SCMP_ARCH_PPC64),
    ("ppc64-le", SCMP_ARCH_PPC64LE),
    ("riscv64", SCMP_ARCH_RISCV64),
    ("s390", SCMP_ARCH_S390),
    ("s390x", SCMP_ARCH_S390X),
];

/// All architectures whose programs may run here. The native one comes last, so that one can deny
/// `seccomp()` and our own calls to it still succeed.
const LOCAL_ARCHS: &[u32] = match NATIVE_ARCH {
    SCMP_ARCH_X32 => &[SCMP_ARCH_X86, SCMP_ARCH_X86_64, SCMP_ARCH_X32],
    SCMP_ARCH_X86_64 => &[SCMP_ARCH_X86, SCMP_ARCH_X32, SCMP_ARCH_X86_64],
    SCMP_ARCH_AARCH64 => &[SCMP_ARCH_ARM, SCMP_ARCH_AARCH64],
    SCMP_ARCH_MIPS => &[SCMP_ARCH_MIPSEL, SCMP_ARCH_MIPS],
    SCMP_ARCH_MIPSEL => &[SCMP_ARCH_MIPS, SCMP_ARCH_MIPSEL],
    SCMP_ARCH_MIPS64 => &[
        SCMP_ARCH_MIPSEL,
        SCMP_ARCH_MIPS,
        SCMP_ARCH_MIPSEL64N32,
        SCMP_ARCH_MIPS64N32,
        SCMP_ARCH_MIPSEL64,
        SCMP_ARCH_MIPS64,
    ],
    SCMP_ARCH_MIPSEL64 => &[
        SCMP_ARCH_MIPS,
        SCMP_ARCH_MIPSEL,
        SCMP_ARCH_MIPS64N32,
        SCMP_ARCH_MIPSEL64N32,
        SCMP_ARCH_MIPS64,
        SCMP_ARCH_MIPSEL64,
    ],
    SCMP_ARCH_PPC64 => &[SCMP_ARCH_PPC, SCMP_ARCH_PPC64LE, SCMP_ARCH_PPC64],
    SCMP_ARCH_PPC64LE => &[SCMP_ARCH_PPC, SCMP_ARCH_PPC64, SCMP_ARCH_PPC64LE],
    SCMP_ARCH_S390X => &[SCMP_ARCH_S390, SCMP_ARCH_S390X],
    _ => &[NATIVE_ARCH],
};

/// Bits of `LOCAL_ARCHS` that [`seccomp_restrict_archs`] took away. They need no more filters.
static BLOCKED_ARCHS: AtomicU32 = AtomicU32::new(0);

pub fn seccomp_local_archs() -> impl Iterator<Item = u32> {
    let blocked = BLOCKED_ARCHS.load(Ordering::Relaxed);
    LOCAL_ARCHS
        .iter()
        .enumerate()
        .filter(move |(i, _)| blocked >> i & 1 == 0)
        .map(|(_, a)| *a)
}

/// A filter for one architecture that leaves the others alone.
pub fn seccomp_init_for_arch(arch: u32, default_action: u32) -> SeccompFilter {
    let mut seccomp = SeccompFilter::new(default_action, SCMP_ACT_ALLOW);
    seccomp.add_arch(if arch == SCMP_ARCH_NATIVE {
        NATIVE_ARCH
    } else {
        arch
    });
    seccomp.log = getenv_bool("SYSTEMD_LOG_SECCOMP") == Ok(true);
    seccomp
}

pub fn is_seccomp_available() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        match secure_getenv_bool("SYSTEMD_SECCOMP") {
            Ok(false) => return false,
            Ok(true) | Err(Errno::ENXIO) => {}
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Failed to parse $SYSTEMD_SECCOMP value, ignoring."
                );
            }
        }
        // Without a program the filter mode fails, but in a different way if it does not exist.
        prctl_safe(libc::PR_GET_SECCOMP, 0, 0, 0, 0).is_ok()
            && prctl_safe(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER.into(),
                0,
                0,
                0,
            ) == Err(Errno::EFAULT)
    })
}

pub fn syscall_filter_set_find(name: &str) -> Option<&'static SyscallFilterSet> {
    SYSCALL_FILTER_SETS.iter().find(|s| s.name == name)
}

/// The names of all system calls in the group, including those in groups it consists of.
fn syscall_filter_set_names(set: &'static SyscallFilterSet) -> Vec<&'static str> {
    set.items()
        .flat_map(|item| match syscall_filter_set_find(item) {
            Some(other) => syscall_filter_set_names(other),
            None => vec![item],
        })
        .collect()
}

fn arch_name(arch: u32) -> &'static str {
    seccomp_arch_to_string(arch).unwrap_or("n/a")
}

/// Loads the filter. Refusal by the kernel is not fatal, as upstream has it: it logs and goes on.
fn load_or_skip(seccomp: &SeccompFilter, arch: u32, what: &str) -> Result {
    match seccomp.load() {
        Err(e @ (Errno::EPERM | Errno::EACCES | Errno::ENOMEM | Errno::EFAULT)) => Err(e),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to {what} for architecture {}, skipping",
                arch_name(arch)
            );
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Adds rules by name, and skips the architecture if one cannot be added.
struct Rules<'a> {
    seccomp: &'a mut SeccompFilter,
    arch: u32,
}

impl Rules<'_> {
    fn add(&mut self, action: u32, name: &str, conditions: &[Condition]) -> Result {
        let syscall = seccomp_syscall_resolve_name(name).ok_or(Errno::EFAULT)?;
        self.seccomp.rule_add_exact(action, syscall, conditions)
    }

    fn add_or_log(
        &mut self,
        action: u32,
        name: &str,
        conditions: &[Condition],
        consequence: &str,
    ) -> Result {
        self.add(action, name, conditions).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to add {name}() rule for architecture {}, {consequence}",
                arch_name(self.arch)
            )
        })
    }

    fn deny(&mut self, name: &str, conditions: &[Condition]) -> Result {
        self.add_or_log(scmp_act_errno(libc::EPERM), name, conditions, "skipping")
    }
}

/// For each local architecture installs a filter that allows everything but what `rules` add. If
/// `rules` fails the architecture is skipped.
fn for_each_arch(what: &str, mut rules: impl FnMut(u32, &mut Rules<'_>) -> Result) -> Result {
    for arch in seccomp_local_archs() {
        let mut seccomp = seccomp_init_for_arch(arch, SCMP_ACT_ALLOW);
        if rules(
            arch,
            &mut Rules {
                seccomp: &mut seccomp,
                arch,
            },
        )
        .is_ok()
        {
            load_or_skip(&seccomp, arch, what)?;
        }
    }
    Ok(())
}

/// Adds a system call or group to a filter under construction, except what is in `exclude`.
/// Returns which system calls the filter covers now.
pub fn seccomp_add_syscall_filter_item(
    seccomp: &mut SeccompFilter,
    name: &'static str,
    action: u32,
    exclude: &[&str],
    log_missing: bool,
    added: &mut Vec<&'static str>,
) -> Result {
    if exclude.contains(&name) {
        return Ok(());
    }
    if name.starts_with('@') {
        let Some(other) = syscall_filter_set_find(name) else {
            log_debug!("Filter set {name} is not known!");
            return Err(Errno::EINVAL);
        };
        return other.items().try_for_each(|item| {
            seccomp_add_syscall_filter_item(seccomp, item, action, exclude, log_missing, added)
        });
    }
    let Some(id) = seccomp_syscall_resolve_name(name) else {
        if log_missing {
            log_debug!("System call {name} is not known, ignoring.");
        }
        return Ok(());
    };
    add_syscall(seccomp, action, id, name, log_missing)?;
    added.push(name);
    Ok(())
}

/// It is fine if the architecture does not have the system call.
fn add_syscall(
    seccomp: &mut SeccompFilter,
    action: u32,
    id: i32,
    name: &str,
    log_missing: bool,
) -> Result {
    match seccomp.rule_add_exact(action, id, &[]) {
        Ok(()) => Ok(()),
        Err(Errno::EDOM) => {
            if log_missing {
                log_debug_errno!(
                    Errno::EDOM,
                    "Failed to add rule for system call {name}() / {id}, ignoring"
                );
            }
            Ok(())
        }
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to add rule for system call {name}() / {id}"
        )),
    }
}

/// An allow list would also deny system calls that are newer than we are, with an error that
/// programs do not expect. For these it is `ENOSYS`, the known ones get the action asked for.
fn override_default_action(default_action: u32) -> u32 {
    match default_action {
        SCMP_ACT_ALLOW | SCMP_ACT_LOG => default_action,
        _ => scmp_act_errno(libc::ENOSYS),
    }
}

/// The part of the above about known system calls, unless `handled` says there is a rule already.
fn add_known(
    seccomp: &mut SeccompFilter,
    action: u32,
    handled: impl Fn(&str, i32) -> bool,
) -> Result {
    let known = &SYSCALL_FILTER_SETS[SYSCALL_FILTER_SETS.len() - 1];
    for name in known.items() {
        // Those of other architectures are left out.
        let Some(id) = seccomp_syscall_resolve_name(name).filter(|id| *id >= 0) else {
            continue;
        };
        if !handled(name, id) {
            add_syscall(seccomp, action, id, name, false)?;
        }
    }
    Ok(())
}

pub fn seccomp_load_syscall_filter_set(
    default_action: u32,
    set: &'static SyscallFilterSet,
    action: u32,
    log_missing: bool,
) -> Result {
    let default_action_override = override_default_action(default_action);
    for arch in seccomp_local_archs() {
        let mut seccomp = seccomp_init_for_arch(arch, default_action_override);
        let mut added = Vec::new();
        for item in set.items() {
            seccomp_add_syscall_filter_item(
                &mut seccomp,
                item,
                action,
                &[],
                log_missing,
                &mut added,
            )
            .map_err(|e| log_debug_errno!(e, "Failed to add filter set"))?;
        }
        if default_action != default_action_override {
            let added: IndexSet<&str> = added.into_iter().collect();
            add_known(&mut seccomp, default_action, |name, _| added.contains(name))?;
        }
        load_or_skip(&seccomp, arch, "install filter set")?;
    }
    Ok(())
}

/// `default_action` is for all system calls that are not in the filter, `action` for those that
/// are, unless the filter has an error for them.
pub fn seccomp_load_syscall_filter_set_raw(
    default_action: u32,
    filter: &SyscallFilter,
    action: u32,
    log_missing: bool,
) -> Result {
    if filter.is_empty() && default_action == SCMP_ACT_ALLOW {
        return Ok(());
    }
    let default_action_override = override_default_action(default_action);
    for arch in seccomp_local_archs() {
        let mut seccomp = seccomp_init_for_arch(arch, default_action_override);
        for (id, error) in filter {
            let a = if *error == SECCOMP_ERROR_NUMBER_KILL {
                SCMP_ACT_KILL_PROCESS
            } else if action == SCMP_ACT_LOG || *error < 0 {
                action
            } else {
                scmp_act_errno(*error)
            };
            let name = seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, *id).unwrap_or("n/a");
            add_syscall(&mut seccomp, a, *id, name, log_missing)?;
        }
        if default_action != default_action_override {
            add_known(&mut seccomp, default_action, |_, id| {
                filter.contains_key(&id)
            })?;
        }
        load_or_skip(&seccomp, arch, "install system call filter")?;
    }
    Ok(())
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SeccompParseFlags: u32 {
        /// The names had a `~` in front.
        const INVERT = 1 << 0;
        /// The filter is an allow list.
        const ALLOW_LIST = 1 << 1;
        /// Complain about unknown names, not only in debug mode.
        const LOG = 1 << 2;
        /// Ignore unknown names.
        const PERMISSIVE = 1 << 3;
    }
}

/// Adds a system call or group to the filter or removes it, depending on whether the filter is an
/// allow list and the names are inverted. `errno_num` is negative if none was specified.
pub fn seccomp_parse_syscall_filter(
    name: &str,
    errno_num: i32,
    filter: &mut SyscallFilter,
    flags: SeccompParseFlags,
    at: SyntaxLocation<'_>,
) -> Result {
    let inverted = flags.contains(SeccompParseFlags::INVERT);
    let allow_list = flags.contains(SeccompParseFlags::ALLOW_LIST);
    let level = if flags.contains(SeccompParseFlags::LOG) {
        LOG_WARNING
    } else {
        LOG_DEBUG
    };
    let permissive = flags.contains(SeccompParseFlags::PERMISSIVE);

    if !inverted && errno_num >= 0 {
        return Err(Errno::EINVAL);
    }
    if name.starts_with('@') {
        let Some(set) = syscall_filter_set_find(name) else {
            if !permissive {
                return Err(Errno::EINVAL);
            }
            log_syntax!(at, level, "Unknown system call group, ignoring: {name}");
            return Ok(());
        };
        // Problems in our own table are not to be blamed on the configuration.
        let flags = flags - SeccompParseFlags::LOG;
        return set
            .items()
            .try_for_each(|i| seccomp_parse_syscall_filter(i, errno_num, filter, flags, at));
    }
    let Some(id) = seccomp_syscall_resolve_name(name) else {
        if !permissive {
            return Err(Errno::EINVAL);
        }
        log_syntax!(at, level, "System call {name} is not known, ignoring.");
        return Ok(());
    };
    // In an allow list an entry with an error is one that is denied.
    if inverted != allow_list || (inverted && allow_list && errno_num >= 0) {
        filter.insert(id, errno_num);
    } else {
        filter.shift_remove(&id);
    }
    Ok(())
}

/// Adds or removes a system call or group. `ENXIO` for unknown groups, unknown system calls are
/// ignored. `EEXIST` if there is an error for it already.
pub fn seccomp_filter_set_add_by_name(filter: &mut SyscallFilter, add: bool, name: &str) -> Result {
    if name.starts_with('@') {
        return seccomp_filter_set_add(
            filter,
            add,
            syscall_filter_set_find(name).ok_or(Errno::ENXIO)?,
        );
    }
    let Some(id) = seccomp_syscall_resolve_name(name) else {
        log_debug!("System call {name} is not known, ignoring.");
        return Ok(());
    };
    if !add {
        filter.shift_remove(&id);
        return Ok(());
    }
    if *filter.entry(id).or_insert(-1) != -1 {
        Err(Errno::EEXIST)
    } else {
        Ok(())
    }
}

pub fn seccomp_filter_set_add(
    filter: &mut SyscallFilter,
    add: bool,
    set: &'static SyscallFilterSet,
) -> Result {
    syscall_filter_set_names(set)
        .into_iter()
        .try_for_each(|n| seccomp_filter_set_add_by_name(filter, add, n))
}

/// Denies all namespaces but those in `retain`.
pub fn seccomp_restrict_namespaces(retain: u64) -> Result {
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Restricting namespace to: {}.",
            namespace_flags_to_string(retain)
        );
    }
    if retain & NAMESPACE_FLAGS_ALL == NAMESPACE_FLAGS_ALL {
        return Ok(());
    }
    let none = retain & NAMESPACE_FLAGS_ALL == 0;
    for_each_arch("install namespace restriction rules", |arch, rules| {
        // The flags of clone3() are out of reach for filters. With this error the C libraries fall
        // back to clone(), as on an older kernel.
        let _ = rules.add_or_log(scmp_act_errno(libc::ENOSYS), "clone3", &[], "ignoring");

        // Even if some namespaces are permitted, joining one without saying of what kind is not.
        // The type is an int, so the upper half of the argument does not matter.
        let any_kind = (1, MaskedEq(u32::MAX.into(), 0));
        rules.deny(
            "setns",
            if none {
                &[]
            } else {
                std::slice::from_ref(&any_kind)
            },
        )?;

        for info in &NAMESPACE_INFO {
            let f = info.clone_flag as u64;
            if retain & f == f {
                log_debug!("Permitting {}.", info.proc_name);
                continue;
            }
            rules.deny("unshare", &[(0, MaskedEq(f, f))])?;
            // There the first two parameters are swapped.
            let flags = if matches!(arch, SCMP_ARCH_S390 | SCMP_ARCH_S390X) {
                1
            } else {
                0
            };
            rules.deny("clone", &[(flags, MaskedEq(f, f))])?;
            if !none {
                rules.deny("setns", &[(1, MaskedEq(f, f))])?;
            }
        }
        Ok(())
    })
}

pub fn seccomp_protect_sysctl() -> Result {
    for_each_arch("install sysctl protection rules", |arch, rules| {
        // These never had that system call.
        if matches!(
            arch,
            SCMP_ARCH_AARCH64 | SCMP_ARCH_LOONGARCH64 | SCMP_ARCH_RISCV64 | SCMP_ARCH_X32
        ) {
            return Err(Errno::EDOM);
        }
        rules.deny("_sysctl", &[])
    })
}

pub fn seccomp_protect_syslog() -> Result {
    for_each_arch("install syslog protection rules", |_, rules| {
        rules.deny("syslog", &[])
    })
}

/// Denies creating sockets of the listed families, or of all others for an allow list.
pub fn seccomp_restrict_address_families(
    address_families: &IndexSet<i32>,
    allow_list: bool,
) -> Result {
    let action = scmp_act_errno(libc::EAFNOSUPPORT);
    for_each_arch("install socket family rules", |arch, rules| {
        // Where sockets can be created with socketcall() too, whose arguments are in memory, this
        // cannot be enforced.
        if !matches!(
            arch,
            SCMP_ARCH_X86_64
                | SCMP_ARCH_X32
                | SCMP_ARCH_ARM
                | SCMP_ARCH_AARCH64
                | SCMP_ARCH_LOONGARCH64
                | SCMP_ARCH_MIPSEL64N32
                | SCMP_ARCH_MIPS64N32
                | SCMP_ARCH_MIPSEL64
                | SCMP_ARCH_MIPS64
                | SCMP_ARCH_RISCV64
        ) {
            return Err(Errno::EOPNOTSUPP);
        }
        let mut block =
            |conditions: &[Condition]| rules.add_or_log(action, "socket", conditions, "skipping");

        if !allow_list {
            // The kernel only looks at the lower half, so comparing all of it could be bypassed.
            return address_families
                .iter()
                .try_for_each(|af| block(&[(0, MaskedEq(u32::MAX.into(), (*af as u32).into()))]));
        }
        let valid = || {
            address_families
                .iter()
                .copied()
                .filter(|af| *af > 0 && *af < af_max())
        };
        let (Some(first), Some(last)) = (valid().min(), valid().max()) else {
            return block(&[]);
        };
        block(&[(0, Lt(first as u64))])?;
        block(&[(0, Gt(last as u64))])?;
        (1..af_max())
            .filter(|af| !address_families.contains(af))
            .try_for_each(|af| block(&[(0, Eq(af as u64))]))
    })
}

/// The error code is a parameter for the tests.
pub fn seccomp_restrict_realtime_full(error_code: i32) -> Result {
    let permitted = [libc::SCHED_OTHER, libc::SCHED_BATCH, libc::SCHED_IDLE];
    let max_policy = permitted.into_iter().max().unwrap_or(0);
    let action = scmp_act_errno(error_code);
    for_each_arch("install realtime protection rules", |_, rules| {
        for p in (0..max_policy).filter(|p| !permitted.contains(p)) {
            let _ = rules.add_or_log(
                action,
                "sched_setscheduler",
                &[(1, Eq(p as u64))],
                "skipping",
            );
        }
        rules.add_or_log(
            action,
            "sched_setscheduler",
            &[(1, Gt(max_policy as u64))],
            "skipping",
        )?;
        // Here the policy is in memory, where filters cannot look.
        let _ = rules.add_or_log(action, "sched_setattr", &[], "ignoring");
        Ok(())
    })
}

pub fn seccomp_restrict_realtime() -> Result {
    seccomp_restrict_realtime_full(libc::EPERM)
}

/// Denies memory that is writable and executable. Returns for how many architectures that worked.
pub fn seccomp_memory_deny_write_execute() -> Result<u32> {
    let exec = libc::PROT_EXEC as u64;
    let write_exec = exec | libc::PROT_WRITE as u64;
    let mut loaded = 0;
    for arch in seccomp_local_archs() {
        // Where shmat() can be made through ipc() it cannot be filtered, so there is a way around
        // this. That is a pity, but no total loss.
        let (filter, block, shmat) = match arch {
            SCMP_ARCH_X86 | SCMP_ARCH_S390 => ("mmap2", Some("mmap"), false),
            SCMP_ARCH_PPC | SCMP_ARCH_PPC64 | SCMP_ARCH_PPC64LE | SCMP_ARCH_S390X => {
                ("mmap", None, false)
            }
            SCMP_ARCH_ARM => ("mmap2", None, true),
            SCMP_ARCH_X86_64
            | SCMP_ARCH_X32
            | SCMP_ARCH_AARCH64
            | SCMP_ARCH_LOONGARCH64
            | SCMP_ARCH_RISCV64 => ("mmap", None, true),
            _ => continue,
        };
        let mut seccomp = seccomp_init_for_arch(arch, SCMP_ACT_ALLOW);
        let mut rules = Rules {
            seccomp: &mut seccomp,
            arch,
        };
        let mut add = || {
            rules.deny(filter, &[(2, MaskedEq(write_exec, write_exec))])?;
            if let Some(block) = block {
                rules.deny(block, &[])?;
            }
            rules.deny("mprotect", &[(2, MaskedEq(exec, exec))])?;
            rules.deny("pkey_mprotect", &[(2, MaskedEq(exec, exec))])?;
            if shmat {
                let shm_exec = libc::SHM_EXEC as u64;
                rules.deny("shmat", &[(2, MaskedEq(shm_exec, shm_exec))])?;
            }
            Ok::<(), Errno>(())
        };
        if add().is_err() {
            continue;
        }
        load_or_skip(&seccomp, arch, "install MemoryDenyWriteExecute= rule")?;
        loaded += 1;
    }
    if loaded == 0 {
        log_debug!("Failed to install any seccomp rules for MemoryDenyWriteExecute=.");
    }
    Ok(loaded)
}

/// Kills whoever makes a system call for an architecture that is not listed. The native one always
/// remains.
pub fn seccomp_restrict_archs(archs: &IndexSet<u32>) -> Result {
    let mut seccomp = SeccompFilter::new(SCMP_ACT_ALLOW, SCMP_ACT_KILL_THREAD);
    seccomp.add_arch(NATIVE_ARCH);
    let already_blocked = BLOCKED_ARCHS.load(Ordering::Relaxed);
    let mut blocked = already_blocked;

    for (i, arch) in LOCAL_ARCHS.iter().enumerate() {
        if *arch == NATIVE_ARCH || already_blocked >> i & 1 != 0 {
            continue;
        }
        // The vdso for x32 needs system calls of x86-64, see https://bugs.debian.org/850047.
        let keep = archs.contains(arch)
            || (*arch == SCMP_ARCH_X86_64
                && NATIVE_ARCH == SCMP_ARCH_X32
                && archs.contains(&SCMP_ARCH_X32));
        if keep {
            seccomp.add_arch(*arch);
        } else {
            blocked |= 1 << i;
        }
    }
    if blocked == already_blocked {
        return Ok(());
    }
    BLOCKED_ARCHS.store(blocked, Ordering::Relaxed);
    match seccomp.load() {
        Err(e @ (Errno::EPERM | Errno::EACCES | Errno::ENOMEM | Errno::EFAULT)) => Err(e),
        Err(e) => {
            log_debug_errno!(e, "Failed to restrict system call architectures, skipping");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Adds the architectures to the set. `EINVAL` for unknown ones.
pub fn parse_syscall_archs<T: AsRef<str>>(l: &[T], archs: &mut IndexSet<u32>) -> Result {
    for s in l {
        archs.insert(seccomp_arch_from_string(s.as_ref())?);
    }
    Ok(())
}

/// Denies writing to the memory of other processes through `ptrace()`, which works around write
/// protection. Unlike with the others it is an error if this does not work for the native
/// architecture.
pub fn seccomp_restrict_ptrace() -> Result {
    for arch in seccomp_local_archs() {
        let mut seccomp = seccomp_init_for_arch(arch, SCMP_ACT_ALLOW);
        let mut rules = Rules {
            seccomp: &mut seccomp,
            arch,
        };
        for request in [libc::PTRACE_POKETEXT, libc::PTRACE_POKEDATA] {
            rules.deny("ptrace", &[(0, Eq(request as u64))])?;
        }
        if let Err(e) = seccomp.load() {
            let fatal = e != Errno::ECANCELED || arch == NATIVE_ARCH;
            let consequence = if fatal { "" } else { ", skipping" };
            log_debug_errno!(
                e,
                "Failed to apply ptrace restrictions for architecture {}{consequence}",
                arch_name(arch)
            );
            if fatal {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Denies changing the execution domain to anything but this one.
pub fn seccomp_lock_personality(personality: u64) -> Result {
    if personality >= PERSONALITY_INVALID {
        return Err(Errno::EINVAL);
    }
    for_each_arch("enable personality lock", |_, rules| {
        rules.deny("personality", &[(0, Ne(personality))])
    })
}

pub fn seccomp_protect_hostname() -> Result {
    for_each_arch("apply hostname restrictions", |_, rules| {
        rules.deny("sethostname", &[])?;
        rules.deny("setdomainname", &[])
    })
}

/// Fails only if none of the rules can be added, as some calls do not exist everywhere.
fn add_any(rules: &mut Rules<'_>, items: &[(&str, i32, &[Condition])]) -> Result {
    let mut r = Err(Errno::EDOM);
    for (name, error, conditions) in items {
        match rules.add(scmp_act_errno(*error), name, conditions) {
            Ok(()) => r = Ok(()),
            Err(e) => {
                log_debug_errno!(e, "Failed to add filter for {name}");
            }
        }
    }
    r
}

fn seccomp_restrict_sxid(rules: &mut Rules<'_>, mode: u32) -> Result {
    let m = MaskedEq(mode.into(), mode.into());
    let creat = MaskedEq(libc::O_CREAT as u64, libc::O_CREAT as u64);
    add_any(
        rules,
        &[
            ("chmod", libc::EPERM, &[(1, m)]),
            ("fchmod", libc::EPERM, &[(1, m)]),
            ("fchmodat", libc::EPERM, &[(2, m)]),
            ("fchmodat2", libc::EPERM, &[(2, m)]),
            ("mkdir", libc::EPERM, &[(1, m)]),
            ("mkdirat", libc::EPERM, &[(2, m)]),
            ("mknod", libc::EPERM, &[(1, m)]),
            ("mknodat", libc::EPERM, &[(2, m)]),
            ("open", libc::EPERM, &[(1, creat), (2, m)]),
            ("openat", libc::EPERM, &[(2, creat), (3, m)]),
            // This one has the mode in memory. With ENOSYS programs fall back to openat().
            ("openat2", libc::ENOSYS, &[]),
            ("creat", libc::EPERM, &[(1, m)]),
        ],
    )
}

/// Denies creating files with the SUID or SGID bit, and setting these.
pub fn seccomp_restrict_suid_sgid() -> Result {
    for_each_arch("apply suid/sgid restrictions", |arch, rules| {
        let suid = seccomp_restrict_sxid(rules, libc::S_ISUID).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to add suid rule for architecture {}, ignoring",
                arch_name(arch)
            )
        });
        let sgid = seccomp_restrict_sxid(rules, libc::S_ISGID).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to add sgid rule for architecture {}, ignoring",
                arch_name(arch)
            )
        });
        suid.or(sgid)
    })
}

/// Splits `uname:EILSEQ` or `@sync:255`. The error is -1 if there is none. Does not check the name.
pub fn parse_syscall_and_errno(s: &str) -> Result<(String, i32)> {
    let (name, e) = match s.split_once(':') {
        Some((name, e)) => (name, seccomp_parse_errno_or_action(e)?),
        None => (s, -1),
    };
    if name.is_empty() {
        Err(Errno::EINVAL)
    } else {
        Ok((name.into(), e))
    }
}

/// Turns system calls that sync to disk into no-ops. Unlike with `SystemCallFilter=~@sync:0`
/// negative descriptors are still refused. `O_SYNC` and `O_DSYNC` are an error, in the hope that
/// programs try again without, except for `openat2()`, where they are out of reach.
pub fn seccomp_suppress_sync() -> Result {
    let success = scmp_act_errno(0);
    for_each_arch("apply sync() suppression", |_, rules| {
        for c in syscall_filter_set_find("@sync")
            .into_iter()
            .flat_map(|s| s.items())
        {
            let has_fd = matches!(
                c,
                "fdatasync" | "fsync" | "sync_file_range" | "sync_file_range2" | "syncfs"
            );
            let valid_fd = (0, Le(i32::MAX as u64));
            let conditions = if has_fd {
                std::slice::from_ref(&valid_fd)
            } else {
                &[]
            };
            if let Err(e) = rules.add(success, c, conditions) {
                log_debug_errno!(e, "Failed to add filter for system call {c}, ignoring");
            }
        }
        for flag in [libc::O_SYNC as u64, libc::O_DSYNC as u64] {
            let condition = MaskedEq(flag, flag);
            let _ = add_any(
                rules,
                &[
                    ("open", libc::EINVAL, &[(1, condition)]),
                    ("openat", libc::EINVAL, &[(2, condition)]),
                ],
            );
        }
        Ok(())
    })
}

pub fn seccomp_errno_or_action_is_valid(n: i32) -> bool {
    n == SECCOMP_ERROR_NUMBER_KILL || (n > 0 && n <= 4095)
}

/// An error by name or number, or `kill`.
pub fn seccomp_parse_errno_or_action(p: &str) -> Result<i32> {
    if p == "kill" {
        Ok(SECCOMP_ERROR_NUMBER_KILL)
    } else {
        parse_errno(p)
    }
}

/// `None` for numbers without a name.
pub fn seccomp_errno_or_action_to_string(num: i32) -> Option<&'static str> {
    if num == SECCOMP_ERROR_NUMBER_KILL {
        Some("kill")
    } else {
        errno_to_name(num)
    }
}

#[cfg(test)]
#[path = "tests/seccomp_util.rs"]
mod tests;
