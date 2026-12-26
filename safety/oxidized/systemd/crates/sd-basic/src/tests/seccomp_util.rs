//! Filters work without privileges once no_new_privs is set, so unlike upstream's these tests do
//! not need root.

use super::*;
use libc::*;

#[path = "in_child.rs"]
mod in_child;
use in_child::{in_child, in_child_of};

/// Runs `f` in a child, as filters cannot be removed again, not even for the test harness.
fn fork_and_wait(f: impl FnOnce()) -> i32 {
    // SAFETY: only called in processes that in_child() started, where no other thread is at work.
    match unsafe { fork() } {
        0 => {
            prctl_safe(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).unwrap();
            refuse_marked_calls();
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_ok();
            // SAFETY: ends the child without running destructors.
            unsafe { _exit(if ok { 0 } else { 1 }) }
        }
        pid => {
            let mut status = -1;
            // SAFETY: waits for the child from above.
            assert_eq!(unsafe { waitpid(pid, &raw mut status, 0) }, pid);
            status
        }
    }
}

/// Does nothing if there is no seccomp.
fn filtered<F: FnOnce()>(f: F) {
    if is_seccomp_available() {
        in_child_of(std::any::type_name::<F>(), || {
            assert_eq!(fork_and_wait(f), 0)
        });
    }
}

/// As the sixth argument it marks calls that only ask what the filters say.
const MARK: u32 = 0x7e57;
const NOT_FILTERED: i32 = 4000;

/// The first filter refuses marked calls with an error of its own. Later filters win unless they
/// permit the call, so the error tells what they do about it, and nothing is ever executed. Without
/// this one could not tell a filter from the kernel refusing something for lack of privileges.
fn refuse_marked_calls() {
    let i = |code: u32, jf, k| sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let mut program = [
        i(
            BPF_LD | BPF_W | BPF_ABS,
            0,
            16 + 5 * 8 + if cfg!(target_endian = "big") { 4 } else { 0 },
        ),
        i(BPF_JMP | BPF_JEQ | BPF_K, 1, MARK),
        i(BPF_RET | BPF_K, 0, scmp_act_errno(NOT_FILTERED)),
        i(BPF_RET | BPF_K, 0, SCMP_ACT_ALLOW),
    ];
    let fprog = sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: the kernel copies the program.
    Errno::result(unsafe { syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &raw const fprog) })
        .unwrap();
}

/// The error the filters have for a call, `None` if they permit it.
fn refused(nr: c_long, args: &[usize]) -> Option<i32> {
    let a = |i: usize| args.get(i).copied().unwrap_or(0);
    // SAFETY: never executed, see above.
    let r = unsafe { syscall(nr, a(0), a(1), a(2), a(3), a(4), MARK as usize) };
    assert_eq!(r, -1);
    let e = std::io::Error::last_os_error().raw_os_error().unwrap();
    // The mark would otherwise stay in its register, and be seen with calls that have no such
    // argument, like that of _exit().
    call(SYS_getppid, &[]).unwrap();
    Some(e).filter(|e| *e != NOT_FILTERED)
}

/// A raw system call, whatever libc would make of the function.
fn call(nr: c_long, args: &[usize]) -> Result<i64> {
    let a = |i: usize| args.get(i).copied().unwrap_or(0);
    // SAFETY: only used with arguments that the kernel refuses or that are of no consequence.
    Errno::result(unsafe { syscall(nr, a(0), a(1), a(2), a(3), a(4), a(5)) })
}

fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).unwrap()
}

#[test]
fn errors_are_split_from_names() {
    let p = |s: &str| parse_syscall_and_errno(s);
    for (s, name, e) in [
        ("uname:EILSEQ", "uname", EILSEQ),
        ("uname:EINVAL", "uname", EINVAL),
        ("@sync:4095", "@sync", 4095),
        ("mount", "mount", -1),
        ("hoge:255", "hoge", 255),
        ("hoge:0", "hoge", 0),
        ("hoge:kill", "hoge", SECCOMP_ERROR_NUMBER_KILL),
    ] {
        assert_eq!(p(s), Ok((name.to_string(), e)));
    }
    for s in ["hoge:4096", "hoge:-3"] {
        assert_eq!(p(s), Err(Errno::ERANGE), "{s}");
    }
    for s in [
        "",
        ":255",
        "hoge:12.3",
        "hoge:123junk",
        "hoge:junk123",
        "hoge:255:EILSEQ",
        "hoge:-EINVAL",
        "hoge:EINVALaaa",
        "hoge:",
    ] {
        assert_eq!(p(s), Err(Errno::EINVAL), "{s}");
    }
    assert_eq!(
        seccomp_errno_or_action_to_string(SECCOMP_ERROR_NUMBER_KILL),
        Some("kill")
    );
    assert_eq!(seccomp_errno_or_action_to_string(EUCLEAN), Some("EUCLEAN"));
    assert!(!seccomp_errno_or_action_is_valid(0) && seccomp_errno_or_action_is_valid(4095));
}

#[test]
fn architectures_have_names() {
    for (n, c) in ARCH_NAMES {
        assert_eq!(seccomp_arch_from_string(n), Ok(*c));
        assert_eq!(seccomp_arch_to_string(*c), Some(*n));
    }
    let mut archs = IndexSet::new();
    parse_syscall_archs(&["native", "x86"], &mut archs).unwrap();
    assert_eq!(
        archs.into_iter().collect::<Vec<_>>(),
        [SCMP_ARCH_NATIVE, SCMP_ARCH_X86]
    );
    assert_eq!(
        parse_syscall_archs(&["pdp11"], &mut IndexSet::new()),
        Err(Errno::EINVAL)
    );
    assert_eq!(LOCAL_ARCHS.last(), Some(&NATIVE_ARCH));
}

#[test]
fn filter_sets_are_ordered() {
    for n in ["", "quux", "@quux"] {
        assert!(syscall_filter_set_find(n).is_none());
    }
    let names: Vec<&str> = SYSCALL_FILTER_SETS.iter().map(|s| s.name).collect();
    assert_eq!((names[0], names[names.len() - 1]), ("@default", "@known"));
    assert!(names[1..names.len() - 1].is_sorted());
    for set in &SYSCALL_FILTER_SETS {
        assert!(!set.help.is_empty());
        // Groups come before system calls.
        let key = |s: &&str| (!s.starts_with('@'), s.to_string());
        assert!(
            set.items().collect::<Vec<_>>().is_sorted_by_key(key),
            "{}",
            set.name
        );
        for item in set.items().filter(|i| i.starts_with('@')) {
            assert!(syscall_filter_set_find(item).is_some());
        }
    }
}

#[test]
fn every_filter_set_can_be_loaded() {
    let load = |set: &'static SyscallFilterSet| {
        fork_and_wait(|| {
            let error = scmp_act_errno(EUCLEAN);
            let allow_list = matches!(set.name, "@default" | "@system-service" | "@known");
            let (default, action) = if allow_list {
                (error, SCMP_ACT_ALLOW)
            } else {
                (SCMP_ACT_ALLOW, error)
            };
            seccomp_load_syscall_filter_set(default, set, action, true).unwrap();
            let r = call(SYS_eventfd2, &[0, EFD_NONBLOCK as usize]);
            if matches!(set.name, "@io-event" | "@default") {
                assert_eq!(r, Err(Errno::EUCLEAN), "{}", set.name);
            } else {
                assert!(r.is_ok(), "{}", set.name);
            }
            // Unknown system calls are not refused like known ones.
            assert_eq!(call(1000, &[]), Err(Errno::ENOSYS));
        })
    };
    if is_seccomp_available() {
        in_child(|| {
            SYSCALL_FILTER_SETS
                .iter()
                .for_each(|set| assert_eq!(load(set), 0, "{}", set.name))
        });
    }
}

#[test]
fn filters_from_settings() {
    let mut filter = SyscallFilter::new();
    let id = |n| seccomp_syscall_resolve_name(n).unwrap();
    let at = SyntaxLocation::default();
    type F = SeccompParseFlags;
    let mut parse = |name: &str, errno, flags| {
        seccomp_parse_syscall_filter(name, errno, &mut filter, flags, at)
    };

    // SystemCallFilter=~@chown uname:EILSEQ, then SystemCallFilter=fchown
    let deny = F::INVERT;
    parse("@chown", -1, deny).unwrap();
    parse("uname", EILSEQ, deny).unwrap();
    parse("fchown", -1, F::empty()).unwrap();
    assert_eq!(parse("fchown", EILSEQ, F::empty()), Err(Errno::EINVAL));
    assert_eq!(parse("@nonsense", -1, deny), Err(Errno::EINVAL));
    assert_eq!(parse("nonsense", -1, deny), Err(Errno::EINVAL));
    parse("@nonsense", -1, deny | F::PERMISSIVE).unwrap();
    parse("nonsense", -1, deny | F::PERMISSIVE).unwrap();
    let mut keys: Vec<i32> = filter.keys().copied().collect();
    let mut expected = [
        "chown", "chown32", "fchown32", "fchownat", "lchown", "lchown32", "uname",
    ]
    .map(id);
    keys.sort_unstable();
    expected.sort_unstable();
    assert_eq!(keys, expected);
    assert_eq!((filter[&id("uname")], filter[&id("chown")]), (EILSEQ, -1));

    // An allow list, where an error denies again.
    let mut filter = SyscallFilter::new();
    seccomp_filter_set_add(&mut filter, true, &SYSCALL_FILTER_SETS[0]).unwrap();
    assert!(
        filter.contains_key(&id("execve")) && filter.contains_key(&id("landlock_restrict_self"))
    );
    seccomp_parse_syscall_filter("execve", EPERM, &mut filter, F::ALLOW_LIST | F::INVERT, at)
        .unwrap();
    assert_eq!(filter[&id("execve")], EPERM);
    seccomp_parse_syscall_filter("futex", -1, &mut filter, F::ALLOW_LIST | F::INVERT, at).unwrap();
    assert!(!filter.contains_key(&id("futex")));
    assert_eq!(
        seccomp_filter_set_add_by_name(&mut filter, true, "execve"),
        Err(Errno::EEXIST)
    );
    seccomp_filter_set_add_by_name(&mut filter, false, "@default").unwrap();
    assert!(filter.is_empty());
    assert_eq!(
        seccomp_filter_set_add_by_name(&mut filter, true, "@nonsense"),
        Err(Errno::ENXIO)
    );
}

#[test]
fn raw_filters() {
    filtered(|| {
        let access = || {
            std::fs::metadata("/")
                .map(drop)
                .map_err(|e| crate::errno::errno_of(&e))
        };
        let probe = || {
            (
                call(SYS_getppid, &[]).is_ok(),
                call(SYS_uname, &[]).unwrap_err(),
            )
        };
        let load = |items: &[(&str, i32)], action| {
            let filter: SyscallFilter = items
                .iter()
                .map(|(n, e)| (seccomp_syscall_resolve_name(n).unwrap(), *e))
                .collect();
            seccomp_load_syscall_filter_set_raw(SCMP_ACT_ALLOW, &filter, action, true).unwrap();
        };
        load(&[], SCMP_ACT_KILL_PROCESS);
        access().unwrap();
        assert_eq!(probe(), (true, Errno::EFAULT));
        load(&[("uname", -1)], scmp_act_errno(EUCLEAN));
        assert_eq!(probe(), (true, Errno::EUCLEAN));
        load(&[("uname", EILSEQ)], scmp_act_errno(EUCLEAN));
        assert_eq!(probe(), (true, Errno::EILSEQ));
        load(&[("getppid", -1)], scmp_act_errno(EUNATCH));
        assert_eq!(call(SYS_getppid, &[]), Err(Errno::EUNATCH));
        access().unwrap();
    });
}

#[test]
fn the_kill_action_ends_the_process() {
    if !is_seccomp_available() {
        return;
    }
    in_child(|| {
        let status = fork_and_wait(|| {
            // No core dump.
            prctl_safe(PR_SET_DUMPABLE, 0, 0, 0, 0).unwrap();
            let uname = seccomp_syscall_resolve_name("uname").unwrap();
            let filter = [(uname, SECCOMP_ERROR_NUMBER_KILL)].into_iter().collect();
            seccomp_load_syscall_filter_set_raw(
                SCMP_ACT_ALLOW,
                &filter,
                scmp_act_errno(EPERM),
                true,
            )
            .unwrap();
            let _ = call(SYS_uname, &[]);
        });
        assert!(WIFSIGNALED(status) && WTERMSIG(status) == SIGSYS);
    });
}

#[test]
fn namespaces_are_restricted() {
    filtered(|| {
        seccomp_restrict_namespaces((CLONE_NEWNS | CLONE_NEWNET) as u64).unwrap();
        // Permitted ones still need privileges, or fail for the descriptor, but not by the filter.
        let setns = |kind: i32| call(SYS_setns, &[usize::MAX, kind as u32 as usize]);
        assert_eq!(setns(CLONE_NEWNS), Err(Errno::EBADF));
        assert_eq!(setns(CLONE_NEWNET), Err(Errno::EBADF));
        for kind in [CLONE_NEWUTS, CLONE_NEWIPC, CLONE_NEWNET | CLONE_NEWUTS, 0] {
            assert_eq!(setns(kind), Err(Errno::EPERM));
        }
        // The kernel ignores the upper half.
        assert_eq!(call(SYS_setns, &[usize::MAX, 1 << 32]), Err(Errno::EPERM));
        for kind in [CLONE_NEWUSER, CLONE_NEWNET | CLONE_NEWUTS] {
            assert_eq!(refused(SYS_unshare, &[kind as usize]), Some(EPERM));
        }
        for kind in [CLONE_NEWNS, CLONE_NEWNET] {
            assert_eq!(refused(SYS_unshare, &[kind as usize]), None);
        }
        assert_eq!(call(SYS_unshare, &[0]), Ok(0));
        assert_eq!(call(SYS_clone3, &[0, 0]), Err(Errno::ENOSYS));
        let pid = call(SYS_clone, &[SIGCHLD as usize]).unwrap();
        if pid == 0 {
            // SAFETY: ends the child.
            unsafe { _exit(0) }
        }
        assert_eq!(
            refused(SYS_clone, &[(CLONE_NEWUSER | SIGCHLD) as usize]),
            Some(EPERM)
        );
    });
}

#[test]
fn single_calls_are_denied() {
    filtered(|| {
        let calls = [SYS_syslog, SYS_sethostname, SYS_setdomainname];
        let ask = refused;
        let refused = || calls.map(|nr| ask(nr, &[1, 1, 1]));
        assert_eq!(refused(), [None; 3]);
        seccomp_protect_syslog().unwrap();
        assert_eq!(refused(), [Some(EPERM), None, None]);
        seccomp_protect_hostname().unwrap();
        assert_eq!(refused(), [Some(EPERM); 3]);
        #[cfg(target_arch = "x86_64")]
        {
            const SYS__SYSCTL: c_long = 156;
            assert_eq!(ask(SYS__SYSCTL, &[]), None);
            seccomp_protect_sysctl().unwrap();
            assert_eq!(ask(SYS__SYSCTL, &[]), Some(EPERM));
        }
    });
}

#[test]
fn address_families_are_restricted() {
    filtered(|| {
        let open =
            |af: usize| call(SYS_socket, &[af, (SOCK_DGRAM | SOCK_CLOEXEC) as usize, 0]).map(drop);
        let (unix, inet, netlink) = (AF_UNIX as usize, AF_INET as usize, AF_NETLINK as usize);
        for af in [unix, inet, netlink] {
            open(af).unwrap();
        }
        let refused = Err(Errno::EAFNOSUPPORT);
        seccomp_restrict_address_families(&[AF_UNIX].into_iter().collect(), false).unwrap();
        open(inet).unwrap();
        open(netlink).unwrap();
        assert_eq!(open(unix), refused);
        assert_eq!(open(1 << 32 | unix), refused);
        seccomp_restrict_address_families(&[AF_INET].into_iter().collect(), true).unwrap();
        open(inet).unwrap();
        for af in [unix, 1 << 32 | unix, netlink] {
            assert_eq!(open(af), refused);
        }
    });
}

#[test]
fn realtime_scheduling_is_denied() {
    filtered(|| {
        let policy = |p: i32| refused(SYS_sched_setscheduler, &[0, p as usize]);
        assert_eq!(policy(SCHED_FIFO), None);
        seccomp_restrict_realtime_full(ENOANO).unwrap();
        for p in [SCHED_IDLE, SCHED_BATCH, SCHED_OTHER] {
            assert_eq!(policy(p), None);
        }
        for p in [SCHED_FIFO, SCHED_RR, SCHED_DEADLINE, 4, -1] {
            assert_eq!(policy(p), Some(ENOANO));
        }
        assert_eq!(refused(SYS_sched_setattr, &[0, 0, 0]), Some(ENOANO));
    });
}

#[test]
fn writable_memory_is_not_executable() {
    filtered(|| {
        let map = |prot: i32| {
            let flags = (MAP_PRIVATE | MAP_ANONYMOUS) as usize;
            call(SYS_mmap, &[0, 4096, prot as usize, flags, usize::MAX, 0])
        };
        map(PROT_WRITE | PROT_EXEC).unwrap();
        assert_eq!(
            seccomp_memory_deny_write_execute(),
            Ok(LOCAL_ARCHS.len() as u32)
        );
        let p = map(PROT_WRITE | PROT_READ).unwrap() as usize;
        map(PROT_EXEC).unwrap();
        assert_eq!(map(PROT_WRITE | PROT_EXEC), Err(Errno::EPERM));
        assert_eq!(
            call(SYS_mprotect, &[p, 4096, PROT_EXEC as usize]),
            Err(Errno::EPERM)
        );
        assert_eq!(
            call(SYS_shmat, &[usize::MAX, 0, SHM_EXEC as usize]),
            Err(Errno::EPERM)
        );
        assert_eq!(call(SYS_shmat, &[usize::MAX, 0, 0]), Err(Errno::EINVAL));
    });
}

#[test]
fn poking_other_processes_is_denied() {
    filtered(|| {
        seccomp_restrict_ptrace().unwrap();
        let no_such = usize::MAX;
        assert_eq!(
            call(SYS_ptrace, &[PTRACE_PEEKTEXT as usize, no_such, 0, 0]),
            Err(Errno::ESRCH)
        );
        for request in [PTRACE_POKETEXT, PTRACE_POKEDATA] {
            assert_eq!(
                call(SYS_ptrace, &[request as usize, no_such, 0, 0]),
                Err(Errno::EPERM)
            );
        }
    });
}

#[test]
fn other_architectures_are_blocked_once() {
    filtered(|| {
        let programs = |c| crate::fileio::get_proc_field("/proc/self/status", c).ok();
        let before = programs("Seccomp_filters:");
        seccomp_restrict_archs(&LOCAL_ARCHS.iter().copied().collect()).unwrap();
        assert_eq!(programs("Seccomp_filters:"), before);
        assert_eq!(seccomp_local_archs().count(), LOCAL_ARCHS.len());
        seccomp_restrict_archs(&IndexSet::new()).unwrap();
        assert_eq!(seccomp_local_archs().collect::<Vec<_>>(), [NATIVE_ARCH]);
        let after = programs("Seccomp_filters:");
        seccomp_restrict_archs(&[SCMP_ARCH_NATIVE].into_iter().collect()).unwrap();
        assert_eq!(programs("Seccomp_filters:"), after);
        call(SYS_getppid, &[]).unwrap();
    });
}

#[test]
fn personality_is_locked() {
    filtered(|| {
        const QUERY: usize = 0xffff_ffff;
        let current = call(SYS_personality, &[QUERY]).unwrap() as usize;
        assert_eq!(seccomp_lock_personality(QUERY as u64), Err(Errno::EINVAL));
        seccomp_lock_personality(current as u64).unwrap();
        assert_eq!(call(SYS_personality, &[current]), Ok(current as i64));
        for p in [current ^ 8, current | ADDR_NO_RANDOMIZE as usize ^ 1, QUERY] {
            assert_eq!(call(SYS_personality, &[p]), Err(Errno::EPERM));
        }
    });
}

#[test]
fn suid_and_sgid_are_denied() {
    filtered(|| {
        let dir = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
        let (file, z) = (cstr(&format!("{dir}/file")), cstr(&format!("{dir}/z")));
        let f = std::fs::File::create(file.to_str().unwrap()).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f) as usize;
        let cwd = AT_FDCWD as usize;
        let (file, z) = (file.as_ptr() as usize, z.as_ptr() as usize);
        let creat = (O_CREAT | O_RDWR | O_CLOEXEC | O_EXCL) as usize;
        let clean = || {
            let _ = call(SYS_unlinkat, &[cwd, z, 0]);
            let _ = call(SYS_unlinkat, &[cwd, z, AT_REMOVEDIR as usize]);
        };
        let mut calls: Vec<(c_long, Box<dyn Fn(usize) -> Vec<usize>>)> = vec![
            (SYS_fchmod, Box::new(move |m| vec![fd, m])),
            (SYS_fchmodat, Box::new(move |m| vec![cwd, file, m])),
            (SYS_fchmodat2, Box::new(move |m| vec![cwd, file, m, 0])),
            (SYS_mkdirat, Box::new(move |m| vec![cwd, z, m])),
            (
                SYS_mknodat,
                Box::new(move |m| vec![cwd, z, S_IFREG as usize | m, 0]),
            ),
            (SYS_openat, Box::new(move |m| vec![cwd, z, creat, m])),
        ];
        #[cfg(target_arch = "x86_64")]
        calls.extend::<Vec<(c_long, Box<dyn Fn(usize) -> Vec<usize>>)>>(vec![
            (SYS_chmod, Box::new(move |m| vec![file, m])),
            (SYS_mkdir, Box::new(move |m| vec![z, m])),
            (
                SYS_mknod,
                Box::new(move |m| vec![z, S_IFREG as usize | m, 0]),
            ),
            (SYS_open, Box::new(move |m| vec![z, creat, m])),
            (SYS_creat, Box::new(move |m| vec![z, m])),
        ]);
        let modes = [0o755, 0o4755, 0o2755, 0o6755];
        for (nr, args) in &calls {
            for m in modes {
                call(*nr, &args(m)).unwrap();
                clean();
            }
        }
        seccomp_restrict_suid_sgid().unwrap();
        for (nr, args) in &calls {
            for m in modes {
                let r = call(*nr, &args(m)).map(drop);
                assert_eq!(
                    r,
                    if m == 0o755 {
                        Ok(())
                    } else {
                        Err(Errno::EPERM)
                    },
                    "{nr} {m:o}"
                );
                clean();
            }
        }
        // The mode is not looked at unless a file is created.
        call(SYS_openat, &[cwd, file, O_RDONLY as usize, 0o4755]).unwrap();
        assert_eq!(call(SYS_openat2, &[cwd, file, 0, 0]), Err(Errno::ENOSYS));
        std::fs::remove_dir_all(&dir).unwrap();
    });
}

#[test]
fn syncing_does_nothing() {
    filtered(|| {
        let max = i32::MAX as usize;
        let calls = [SYS_fdatasync, SYS_fsync, SYS_syncfs];
        for nr in calls {
            assert_eq!(call(nr, &[max]), Err(Errno::EBADF));
        }
        seccomp_suppress_sync().unwrap();
        for nr in calls {
            assert_eq!(call(nr, &[max]), Ok(0));
            assert_eq!(call(nr, &[usize::MAX]), Err(Errno::EBADF));
        }
        let open = |flags: i32| {
            call(
                SYS_openat,
                &[
                    AT_FDCWD as usize,
                    c"/dev/null".as_ptr() as usize,
                    flags as usize,
                ],
            )
            .map(drop)
        };
        assert_eq!(open(O_RDWR | O_SYNC), Err(Errno::EINVAL));
        assert_eq!(open(O_RDWR | O_DSYNC), Err(Errno::EINVAL));
        open(O_RDWR).unwrap();
    });
}
