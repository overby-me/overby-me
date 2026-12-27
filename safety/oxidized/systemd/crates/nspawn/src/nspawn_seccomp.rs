//! `src/nspawn/nspawn-seccomp.c`: which system calls the container may make.

use indexmap::IndexSet;
use sd_basic::capability_util::*;
use sd_basic::seccomp_bpf::{Compare, SCMP_ACT_ALLOW, SeccompFilter, scmp_act_errno};
use sd_basic::seccomp_util::{
    is_seccomp_available, seccomp_add_syscall_filter_item, seccomp_arch_to_string,
    seccomp_init_for_arch, seccomp_local_archs, seccomp_restrict_address_families,
};
use sd_basic::syscall_list::seccomp_syscall_resolve_name;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning_errno};

/// Allowed to everybody. Left out on purpose are the groups @cpu-emulation, @obsolete, @pkey and @swap,
/// and fanotify_init, fanotify_mark, kexec_file_load, kexec_load, lookup_dcookie, nfsservctl,
/// open_by_handle_at, perf_event_open and quotactl.
const ALLOW_LIST: &[&str] = &[
    "@aio",
    "@basic-io",
    "@chown",
    "@default",
    "@file-system",
    "@io-event",
    "@ipc",
    "@keyring",
    "@mount",
    "@network-io",
    "@process",
    "@resources",
    "@setuid",
    "@signal",
    "@sync",
    "@timer",
    "arm_fadvise64_64",
    "brk",
    "cachestat",
    "capget",
    "capset",
    "copy_file_range",
    "fadvise64",
    "fadvise64_64",
    "flock",
    "get_mempolicy",
    "getcpu",
    "getpriority",
    "getrandom",
    "ioctl",
    "ioprio_get",
    "kcmp",
    "madvise",
    "mincore",
    "mprotect",
    "mremap",
    "name_to_handle_at",
    "oldolduname",
    "olduname",
    "personality",
    "readahead",
    "readdir",
    "remap_file_pages",
    "sched_get_priority_max",
    "sched_get_priority_min",
    "sched_getaffinity",
    "sched_getattr",
    "sched_getparam",
    "sched_getscheduler",
    "sched_rr_get_interval",
    "sched_rr_get_interval_time64",
    "sched_yield",
    "sendfile",
    "sendfile64",
    "setdomainname",
    "setfsgid",
    "setfsgid32",
    "setfsuid",
    "setfsuid32",
    "sethostname",
    "setpgid",
    "setsid",
    "splice",
    "sysinfo",
    "tee",
    "umask",
    "uname",
    "userfaultfd",
    "vmsplice",
];

/// Allowed if the container has the capability.
const ALLOW_WITH_CAPABILITY: &[(u32, &str)] = &[
    (CAP_SYS_TIME, "@clock"),
    (CAP_SYS_MODULE, "@module"),
    (CAP_SYS_RAWIO, "@raw-io"),
    (CAP_IPC_LOCK, "@memlock"),
    (CAP_SYS_PACCT, "acct"),
    (CAP_SYS_PTRACE, "process_vm_readv"),
    (CAP_SYS_PTRACE, "process_vm_writev"),
    (CAP_SYS_PTRACE, "ptrace"),
    (CAP_SYS_BOOT, "reboot"),
    (CAP_SYSLOG, "syslog"),
    (CAP_SYS_TTY_CONFIG, "vhangup"),
    (CAP_BPF, "bpf"),
];

fn arch_name(arch: u32) -> &'static str {
    seccomp_arch_to_string(arch).unwrap_or("n/a")
}

fn add_syscall_filters(
    ctx: &mut SeccompFilter,
    arch: u32,
    cap_list_retain: u64,
    syscall_allow_list: &[&'static str],
    syscall_deny_list: &[&str],
) -> Result {
    let mut added = Vec::new();

    let with_capability = ALLOW_WITH_CAPABILITY
        .iter()
        .filter(|(cap, _)| cap_list_retain >> cap & 1 != 0)
        .map(|(_, name)| *name);
    for name in ALLOW_LIST.iter().copied().chain(with_capability) {
        seccomp_add_syscall_filter_item(
            ctx,
            name,
            SCMP_ACT_ALLOW,
            syscall_deny_list,
            false,
            &mut added,
        )
        .map_err(|e| log_error_errno!(e, "Failed to add syscall filter item {name}"))?;
    }

    for p in syscall_allow_list {
        if let Err(e) = seccomp_add_syscall_filter_item(
            ctx,
            p,
            SCMP_ACT_ALLOW,
            syscall_deny_list,
            true,
            &mut added,
        ) {
            log_warning_errno!(
                e,
                "Failed to add rule for system call {p} on {}, ignoring",
                arch_name(arch)
            );
        }
    }

    // What is not known gets the default action ENOSYS, but what is known and not allowed EPERM.
    let action = scmp_act_errno(libc::EPERM);
    if let Err(e) =
        seccomp_add_syscall_filter_item(ctx, "@known", action, &added, true, &mut Vec::new())
    {
        log_warning_errno!(
            e,
            "Failed to add rule for @known set on {}, ignoring",
            arch_name(arch)
        );
    }

    Ok(())
}

fn load(seccomp: &SeccompFilter, arch: u32, what: &str) -> Result {
    match seccomp.load() {
        Ok(()) => Ok(()),
        // These are fatal for all architectures.
        Err(e @ (Errno::EPERM | Errno::EACCES | Errno::ENOMEM | Errno::EFAULT)) => {
            Err(log_error_errno!(e, "Failed to install {what}"))
        }
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to install filter set for architecture {}, skipping",
                arch_name(arch)
            );
            Ok(())
        }
    }
}

pub fn setup_seccomp(
    cap_list_retain: u64,
    syscall_allow_list: &[String],
    syscall_deny_list: &[String],
    restrict_address_families: Option<&IndexSet<i32>>,
    restrict_address_families_is_allowlist: bool,
) -> Result {
    if !is_seccomp_available() {
        log_debug!(
            "SECCOMP features not detected in the kernel or disabled at runtime, disabling SECCOMP filtering"
        );
        return Ok(());
    }

    let allow_list: Vec<&'static str> = syscall_allow_list
        .iter()
        .map(|s| &*s.clone().leak())
        .collect();
    let deny_list: Vec<&str> = syscall_deny_list.iter().map(String::as_str).collect();
    for arch in seccomp_local_archs() {
        log_debug!("Applying allow list on architecture: {}", arch_name(arch));

        // This is for system calls that are not in @known, see above.
        let mut seccomp = seccomp_init_for_arch(arch, scmp_act_errno(libc::ENOSYS));
        add_syscall_filters(&mut seccomp, arch, cap_list_retain, &allow_list, &deny_list)?;
        load(&seccomp, arch, "seccomp filter")?;
    }

    for arch in seccomp_local_archs() {
        log_debug!(
            "Applying NETLINK_AUDIT mask on architecture: {}",
            arch_name(arch)
        );

        // Audit does not work in containers. EAFNOSUPPORT for its sockets is how programs find out that
        // the kernel does not have it.
        let mut seccomp = seccomp_init_for_arch(arch, SCMP_ACT_ALLOW);
        let conditions = [
            (
                0,
                Compare::MaskedEq(u32::MAX.into(), libc::AF_NETLINK as u64),
            ),
            (
                2,
                Compare::MaskedEq(u32::MAX.into(), libc::NETLINK_AUDIT as u64),
            ),
        ];
        let r = seccomp_syscall_resolve_name("socket")
            .ok_or(Errno::EINVAL)
            .and_then(|nr| {
                seccomp.rule_add_exact(scmp_act_errno(libc::EAFNOSUPPORT), nr, &conditions)
            });
        if let Err(e) = r {
            log_debug_errno!(e, "Failed to add audit seccomp rule, ignoring");
            continue;
        }
        load(&seccomp, arch, "seccomp audit filter")?;
    }

    let none = IndexSet::new();
    let families = restrict_address_families.unwrap_or(&none);
    if restrict_address_families_is_allowlist || !families.is_empty() {
        seccomp_restrict_address_families(families, restrict_address_families_is_allowlist)
            .map_err(|e| log_error_errno!(e, "Failed to install address family filter"))?;
    }

    Ok(())
}
