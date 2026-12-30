use super::*;
use crate::env_util::set_unset_env;
use crate::path_util::find_executable;
use crate::pidref::KillOnDrop;
use crate::rm_rf::RemoveOnDrop;
use crate::strv::strv_new;
use crate::tmpfile_util::mkdtemp_malloc;
use ProcessCmdlineFlags as C;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[path = "alone.rs"]
mod alone;
use alone::{alone, forked};

/// Forks and leaves the child with the exit status `f` returns, 101 if it panics.
fn fork(name: &str, flags: ForkFlags, f: impl FnOnce() -> i32) -> PidRef {
    match pidref_safe_fork(name, flags | ForkFlags::LOG).unwrap() {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            let status = catch_unwind(AssertUnwindSafe(f)).unwrap_or(101);
            // SAFETY: a child must not run the exit handlers of its parent.
            unsafe { libc::_exit(status) }
        }
    }
}

/// A child that does nothing until it is killed at the end of the scope.
fn frozen(flags: ForkFlags) -> KillOnDrop {
    let flags = flags | ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL | ForkFlags::FREEZE;
    KillOnDrop {
        pidref: fork("(frozen)", flags, || 1),
        signal: libc::SIGKILL,
    }
}

#[test]
fn the_name_is_escaped() {
    // The name belongs to the thread, and so does what is compared here.
    let one = |input: &str, expected: &str| {
        proc_set_comm(input).unwrap();
        assert_eq!(pid_get_comm(0).unwrap(), expected);
    };
    one("", "");
    one("foo", "foo");
    one("012345678901234", "012345678901234");
    one("0123456789012345", "012345678901234");
    let escaped = "\\303\\244\\303\\266\\303\\274\\303\\237";
    for prefix in ["", "x", "xx", "xxx", "xxxx", "xxxxx"] {
        one(&format!("{prefix}äöüß"), &format!("{prefix}{escaped}"));
    }
}

#[test]
fn every_process_can_be_asked() {
    let own = getpid_cached();
    for pid in proc_dir_pids().unwrap() {
        let gone = |e| matches!(e, Errno::ESRCH | Errno::ENOENT) && pid != own && pid != 1;
        match pid_get_cmdline(pid, None, C::COMM_FALLBACK) {
            Ok(s) => assert!(!s.is_empty()),
            Err(e) => assert!(gone(e), "{pid} {e}"),
        }
        match pid_get_cmdline_strv(pid, C::COMM_FALLBACK) {
            Ok(l) => assert!(!l.is_empty()),
            Err(e) => assert!(gone(e), "{pid} {e}"),
        }
        assert!(pid_get_comm(pid).map_or_else(gone, |s| !s.is_empty()));
        assert!(pid_get_uid(pid).map_or_else(gone, |_| true));
        assert!(get_process_gid(pid).map_or_else(gone, |_| true));
        assert!(pid_get_start_time(pid).map_or_else(gone, |_| true));
        for columns in [1, 8] {
            let n = pid_get_cmdline(pid, Some(columns), C::COMM_FALLBACK)
                .map(|s| crate::utf8::utf8_console_width(&s));
            assert!(n.map_or_else(gone, |n| n.unwrap() <= columns), "{pid}");
        }
    }
    assert_eq!(pid_is_kernel_thread(1), Ok(false));
    assert_eq!(
        get_process_exe(0).unwrap(),
        std::fs::read_link("/proc/self/exe")
            .unwrap()
            .to_str()
            .unwrap()
    );
    assert_eq!(get_process_root(0).as_deref(), Ok("/"));
    assert!(get_process_environ(own).unwrap().contains("PATH="));
}

#[test]
fn command_lines_are_quoted_and_cut() {
    if !alone(module_path!(), "command_lines_are_quoted_and_cut") {
        return;
    }
    forked(|| {
        use nix::sched::{CloneFlags, unshare};
        // Ordinary users need a user namespace to put another file over the one in /proc/.
        if unshare(CloneFlags::CLONE_NEWNS).is_err()
            && unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWUSER).is_err()
        {
            return;
        }
        let t = mkdtemp_malloc(None).unwrap();
        let _cleanup = RemoveOnDrop(Some(t.clone()));
        let file = format!("{t}/cmdline");
        std::fs::write(&file, "").unwrap();
        use nix::mount::{MsFlags, mount};
        let private = MsFlags::MS_PRIVATE | MsFlags::MS_REC;
        mount(None::<&str>, "/", None::<&str>, private, None::<&str>).unwrap();
        mount(
            Some(file.as_str()),
            "/proc/self/cmdline",
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();

        let set = |contents: &[u8]| std::fs::write(&file, contents).unwrap();
        let get = |columns, flags| pid_get_cmdline(0, columns, flags);
        let cut = |expected: &[&str]| {
            for (columns, expected) in expected.iter().enumerate() {
                assert_eq!(
                    get(Some(columns), C::COMM_FALLBACK).as_deref(),
                    Ok(*expected),
                    "{columns}"
                );
            }
        };

        proc_set_comm("testa").unwrap();
        assert_eq!(get(None, C::empty()), Err(Errno::ENOENT));
        assert_eq!(get(None, C::COMM_FALLBACK).as_deref(), Ok("[testa]"));
        assert_eq!(
            get(None, C::COMM_FALLBACK | C::QUOTE).as_deref(),
            Ok("\"[testa]\"")
        );
        cut(&[
            "", "…", "[…", "[t…", "[te…", "[tes…", "[test…", "[testa]", "[testa]",
        ]);
        assert_eq!(
            pid_get_cmdline_strv(0, C::COMM_FALLBACK).unwrap(),
            ["[testa]"]
        );

        set(b"foo\0bar\0");
        for flags in [C::empty(), C::COMM_FALLBACK] {
            assert_eq!(get(None, flags).as_deref(), Ok("foo bar"));
            assert_eq!(pid_get_cmdline_strv(0, flags).unwrap(), ["foo", "bar"]);
        }
        set(b"foo\0bar\0quux");
        assert_eq!(get(None, C::empty()).as_deref(), Ok("foo bar quux"));
        cut(&[
            "",
            "…",
            "f…",
            "fo…",
            "foo…",
            "foo …",
            "foo b…",
            "foo ba…",
            "foo bar…",
            "foo bar …",
            "foo bar q…",
            "foo bar qu…",
            "foo bar quux",
            "foo bar quux",
            "foo bar quux",
        ]);
        assert_eq!(
            pid_get_cmdline_strv(0, C::empty()).unwrap(),
            ["foo", "bar", "quux"]
        );

        set(b"");
        proc_set_comm("aaaa bbbb cccc").unwrap();
        assert_eq!(
            get(None, C::COMM_FALLBACK).as_deref(),
            Ok("[aaaa bbbb cccc]")
        );
        assert_eq!(get(Some(10), C::COMM_FALLBACK).as_deref(), Ok("[aaaa bbb…"));
        assert_eq!(
            get(Some(12), C::COMM_FALLBACK).as_deref(),
            Ok("[aaaa bbbb …")
        );
        assert_eq!(
            pid_get_cmdline_strv(0, C::COMM_FALLBACK).unwrap(),
            ["[aaaa bbbb cccc]"]
        );

        set(b"foo\0'bar'\0\"bar$\"\0x y z\0!``\0\0");
        assert_eq!(
            get(None, C::QUOTE).as_deref(),
            Ok("foo \"'bar'\" \"\\\"bar\\$\\\"\" \"x y z\" \"!\\`\\`\"")
        );
        assert_eq!(
            get(None, C::QUOTE_POSIX).as_deref(),
            Ok("foo $'\\'bar\\'' $'\"bar$\"' $'x y z' $'!``'")
        );
        assert_eq!(
            pid_get_cmdline_strv(0, C::empty()).unwrap(),
            ["foo", "'bar'", "\"bar$\"", "x y z", "!``"]
        );

        set(b"foo\0\x01\x02\x03\0\0\0");
        assert_eq!(
            get(None, C::QUOTE).as_deref(),
            Ok("foo \"\\001\\002\\003\"")
        );
        assert_eq!(
            get(None, C::QUOTE_POSIX).as_deref(),
            Ok("foo $'\\001\\002\\003'")
        );
        assert_eq!(
            pid_get_cmdline_strv(0, C::empty()).unwrap(),
            ["foo", "\x01\x02\x03"]
        );
    });
}

#[test]
fn personalities_are_named_after_architectures() {
    let native = native_architecture().as_str();
    assert_eq!(personality_to_string(PER_LINUX), Some(native));
    assert_eq!(personality_from_string(native), Some(PER_LINUX));
    assert_eq!(personality_to_string(PERSONALITY_INVALID), None);
    assert_eq!(personality_from_string(""), None);
    if cfg!(target_arch = "x86_64") {
        assert_eq!(native, "x86-64");
        assert_eq!(personality_to_string(PER_LINUX32), Some("x86"));
        assert_eq!(personality_from_string("x86"), Some(PER_LINUX32));
        assert_eq!(personality_from_string("ia64"), None);
    }
    assert_eq!(opinionated_personality(), Ok(PER_LINUX));
}

#[test]
fn children_are_waited_for() {
    if !alone(module_path!(), "children_are_waited_for") {
        return;
    }
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::REOPEN_LOG;
    let child = fork("(test-child)", flags, || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        88
    });
    assert_eq!(pidref_is_unwaited(&child), Ok(true));
    assert_eq!(pidref_is_my_child(&child), Ok(true));
    let status = pidref_wait_for_terminate(&child).unwrap();
    assert_eq!(
        (status.pid, status.code, status.status),
        (child.pid, libc::CLD_EXITED, 88)
    );
    assert!(siginfo_code_is_dead(status.code));

    let gone = PidRef::from_pid(child.pid);
    assert_eq!(pidref_is_unwaited(&gone), Ok(false));
    assert_eq!(pidref_is_alive(&gone), Ok(false));
    assert_eq!(pidref_is_alive(&child), Ok(false));
    assert_eq!(pid_is_unwaited(getpid_cached()), Ok(true));
    assert_eq!(pid_is_alive(getpid_cached()), Ok(true));
    assert!(pid_is_unwaited(-1).is_err());
    assert!(pid_is_alive(-1).is_err());
    assert_eq!(pid_is_my_child(getpid_cached()), Ok(false));

    let check = |child: &PidRef| {
        pidref_wait_for_terminate_and_check(Some("(test)"), child, WaitFlags::empty())
    };
    assert_eq!(check(&fork("(test)", ForkFlags::empty(), || 7)), Ok(7));
    let child = frozen(ForkFlags::empty());
    pidref_kill(&child.pidref, libc::SIGTERM).unwrap();
    assert_eq!(check(&child.pidref), Err(Errno::EPROTO));
    assert_eq!(check(&PidRef::from_pid(1)), Err(Errno::ECHILD));

    let failed = pidref_safe_fork("(test)", ForkFlags::WAIT);
    if matches!(failed, Ok(ForkResult::Child(_))) {
        // SAFETY: as in fork() above.
        unsafe { libc::_exit(1) }
    }
    assert_eq!(failed.err(), Some(Errno::EPROTO));
}

#[test]
fn children_are_set_up_as_requested() {
    if !alone(module_path!(), "children_are_set_up_as_requested") {
        return;
    }
    let [null, zero] = ["/dev/null", "/dev/zero"].map(|p| std::fs::File::open(p).unwrap());
    let mut fds = [zero.as_raw_fd(), null.as_raw_fd()];
    set_unset_env("NOTIFY_SOCKET", Some("/dev/null"), true).unwrap();
    let blocked = crate::signal_util::BlockSignals::new(&[libc::SIGUSR1]).unwrap();
    let flags = ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::PACK_FDS
        | ForkFlags::CLOEXEC_OFF
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::WAIT;
    if let ForkResult::Child(me) = pidref_safe_fork_full("(setup)", None, &mut fds, flags).unwrap()
    {
        let as_wanted = || {
            let link = |fd: RawFd| std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
            let mut deathsig: libc::c_int = 0;
            let address = (&raw mut deathsig) as u64;
            // SAFETY: the kernel writes an integer.
            unsafe { prctl_with_address(libc::PR_GET_PDEATHSIG, address, 0, 0, 0) }.unwrap();
            fds == [3, 4]
                && [0, 1, 2, 3, 4].map(link)
                    == [
                        "/dev/null",
                        "/dev/null",
                        "/dev/null",
                        "/dev/zero",
                        "/dev/null",
                    ]
                    .map(std::path::PathBuf::from)
                && pid_get_comm(0).unwrap() == "(setup)"
                && pidref_is_self(&me)
                && deathsig == libc::SIGTERM
                && crate::signal_util::signal_is_blocked(libc::SIGUSR1) == Ok(false)
                && crate::env_util::getenv("NOTIFY_SOCKET").is_none()
        };
        // SAFETY: as in fork() above.
        unsafe {
            libc::_exit(
                if catch_unwind(AssertUnwindSafe(as_wanted)).unwrap_or(false) {
                    0
                } else {
                    1
                },
            )
        }
    }
    drop(blocked);

    forked(|| assert_eq!(getpid_cached(), nix::unistd::getpid().as_raw()));
}

#[test]
fn detached_children_are_reparented() {
    if !alone(module_path!(), "detached_children_are_reparented") {
        return;
    }
    let child = fork("(detached)", ForkFlags::DETACH | ForkFlags::FREEZE, || 1);
    let ppid = pidref_get_ppid(&child);
    pidref_kill(&child, libc::SIGKILL).unwrap();
    assert_ne!(ppid, Ok(getpid_cached()));

    forked(|| {
        assert_eq!(is_reaper_process(), Ok(false));
        make_reaper_process(true).unwrap();
        assert_eq!(is_reaper_process(), Ok(true));
        // Now it is ours to reap without an intermediary.
        let child = fork("(detached)", ForkFlags::DETACH | ForkFlags::FREEZE, || 1);
        assert_eq!(pidref_get_ppid(&child), Ok(getpid_cached()));
        pidref_kill(&child, libc::SIGKILL).unwrap();
        assert_eq!(
            pidref_wait_for_terminate(&child).unwrap().status,
            libc::SIGKILL
        );
    });

    // PID 1 of a namespace always is one.
    match pidref_safe_fork(
        "(newpid1)",
        ForkFlags::NEW_USERNS | ForkFlags::NEW_PIDNS | ForkFlags::WAIT,
    ) {
        Ok(ForkResult::Child(_)) => {
            let good = getpid_cached() == 1 && is_reaper_process() == Ok(true);
            // SAFETY: as in fork() above.
            unsafe { libc::_exit(if good { 0 } else { 1 }) }
        }
        r => assert!(
            r.is_ok()
                || !crate::namespace_util::userns_supported()
                || r.is_err_and(errno_is_privilege)
        ),
    }
}

#[test]
fn parents_lead_to_the_first_process() {
    assert_eq!(pid_get_ppid(1), Err(Errno::EADDRNOTAVAIL));
    let pid_max: libc::pid_t = read_one_line_file("/proc/sys/kernel/pid_max")
        .unwrap()
        .parse()
        .unwrap();
    if pid_max < PID_T_MAX {
        assert_eq!(pid_get_ppid(pid_max + 1), Err(Errno::ESRCH));
    }

    let mut pid = 0;
    let mut pidref = pidref_set_self().unwrap();
    loop {
        let ppid = pid_get_ppid(pid);
        assert_eq!(pidref_get_ppid(&pidref), ppid);
        match pidref_get_ppid_as_pidref(&pidref) {
            Ok(parent) => pidref = parent,
            Err(e) => {
                assert_eq!((e, ppid), (Errno::EADDRNOTAVAIL, Err(e)));
                break;
            }
        }
        pid = ppid.unwrap();
        assert_eq!(pidref.pid, pid);
    }
}

fn nice() -> i32 {
    // SAFETY: plain query.
    unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
}

#[test]
fn the_nice_level_gets_as_close_as_allowed() {
    if !alone(module_path!(), "the_nice_level_gets_as_close_as_allowed") {
        return;
    }
    forked(|| {
        use nix::sys::resource::{Resource, getrlimit, setrlimit};
        // A limit of 30 equals the nice level -10.
        let privileged = setrlimit(Resource::RLIMIT_NICE, 30, 30).is_ok()
            && nix::unistd::User::from_name("nobody")
                .ok()
                .flatten()
                .is_some_and(|nobody| {
                    nix::unistd::setresgid(nobody.gid, nobody.gid, nobody.gid).is_ok()
                        && nix::unistd::setresuid(nobody.uid, nobody.uid, nobody.uid).is_ok()
                });
        let start = nice();
        for level in start..(start + 3).min(20) {
            assert_eq!(setpriority_closest(level), Ok(true));
            assert_eq!(nice(), level);
        }
        if privileged {
            for (level, exact, expected) in [
                (-10, true, -10),
                (-9, true, -9),
                (-11, false, -10),
                (-8, true, -8),
                (-12, false, -10),
            ] {
                assert_eq!(setpriority_closest(level), Ok(exact));
                assert_eq!(nice(), expected);
            }
        } else if getrlimit(Resource::RLIMIT_NICE) == Ok((0, 0))
            && have_effective_cap(crate::capability_util::CAP_SYS_NICE) == Ok(false)
        {
            let current = nice();
            assert_eq!(setpriority_closest(current - 1), Ok(false));
            assert_eq!(nice(), current);
        }
    });
}

#[test]
fn the_oom_score_adjustment_can_be_kept() {
    if !alone(module_path!(), "the_oom_score_adjustment_can_be_kept") {
        return;
    }
    let a = get_oom_score_adjust().unwrap();
    match set_oom_score_adjust(-1000) {
        Ok(()) => assert_eq!(get_oom_score_adjust(), Ok(-1000)),
        // This is not a matter of privileges if we are there already.
        Err(e) => assert!(errno_is_privilege(e)),
    }
    assert_eq!(set_oom_score_adjust(1001), Err(Errno::EINVAL));
    assert_eq!(set_oom_score_adjust(a), Ok(()));
    assert_eq!(get_oom_score_adjust(), Ok(a));
}

#[test]
fn threads_are_counted() {
    if !alone(module_path!(), "threads_are_counted") {
        return;
    }
    forked(|| {
        assert_eq!(get_process_threads(0), Ok(1));
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    barrier.wait();
                    barrier.wait();
                });
            }
            barrier.wait();
            assert_eq!(get_process_threads(0), Ok(3));
            barrier.wait();
        });
    });
}

#[test]
fn processes_are_compared_by_start_and_root() {
    if !alone(module_path!(), "processes_are_compared_by_start_and_root") {
        return;
    }
    let own = pidref_set_self().unwrap();
    let child = frozen(ForkFlags::CLOSE_ALL_FDS | ForkFlags::REOPEN_LOG);
    assert!(pidref_get_start_time(&child.pidref).unwrap() >= pidref_get_start_time(&own).unwrap());

    assert_eq!(pidref_from_same_root_fs(Some(&own), Some(&own)), Ok(true));
    assert_eq!(
        pidref_from_same_root_fs(None, Some(&child.pidref)),
        Ok(true)
    );
    assert_eq!(
        pidref_from_same_root_fs(Some(&PidRef::default()), None),
        Err(Errno::ESRCH)
    );

    let (mut reader, mut writer) = std::io::pipe().unwrap();
    let flags = ForkFlags::DEATHSIG_SIGKILL | ForkFlags::RESET_SIGNALS;
    let moved = fork("(chroot)", flags, || {
        writer
            .write_all(&[nix::unistd::chroot("/usr").is_ok().into()])
            .unwrap();
        freeze()
    });
    let moved = KillOnDrop {
        pidref: moved,
        signal: libc::SIGKILL,
    };
    let mut done = [0];
    reader.read_exact(&mut done).unwrap();
    if done == [1] {
        assert_eq!(
            pidref_from_same_root_fs(Some(&own), Some(&moved.pidref)),
            Ok(false)
        );
        assert_eq!(
            pidref_from_same_root_fs(Some(&moved.pidref), Some(&own)),
            Ok(false)
        );
    }
}

#[test]
fn variables_of_other_processes_are_read() {
    if !alone(module_path!(), "variables_of_other_processes_are_read") {
        return;
    }
    let pid = getpid_cached();
    let env: Vec<(String, String)> = std::env::vars().collect();
    assert!(!env.is_empty());
    forked(|| {
        for (name, value) in &env {
            assert_eq!(
                getenv_for_pid(pid, name).as_ref(),
                Ok(&Some(value.clone())),
                "{name}"
            );
        }
        assert_eq!(getenv_for_pid(pid, "HOGEHOGE"), Ok(None));
    });
    assert_eq!(
        getenv_for_pid(0, "PATH").unwrap(),
        std::env::var("PATH").ok()
    );
    assert_eq!(getenv_for_pid(-1, "PATH"), Err(Errno::EINVAL));
}

#[test]
fn signal_masks_of_other_processes_are_read() {
    if !alone(module_path!(), "signal_masks_of_other_processes_are_read") {
        return;
    }
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    let child = fork(
        "(signals)",
        ForkFlags::DEATHSIG_SIGKILL | ForkFlags::RESET_SIGNALS,
        || {
            crate::signal_util::nop_signals(&[libc::SIGUSR2]).unwrap();
            crate::signal_util::sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGUSR1]).unwrap();
            writer.write_all(b"x").unwrap();
            freeze()
        },
    );
    let child = KillOnDrop {
        pidref: child,
        signal: libc::SIGKILL,
    };
    reader.read_exact(&mut [0]).unwrap();
    let has = |sig| {
        (
            pidref_has_sigblk(&child.pidref, sig),
            pidref_has_sigcgt(&child.pidref, sig),
        )
    };
    assert_eq!(has(libc::SIGUSR1), (Ok(true), Ok(false)));
    assert_eq!(has(libc::SIGUSR2), (Ok(false), Ok(true)));
    assert_eq!(has(0), (Err(Errno::EINVAL), Err(Errno::EINVAL)));
}

#[test]
fn empty_files_are_not_run_as_shell_scripts() {
    if !alone(module_path!(), "empty_files_are_not_run_as_shell_scripts") {
        return;
    }
    let t = mkdtemp_malloc(None).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    let empty = format!("{t}/test-process-util-empty");
    std::fs::write(&empty, "").unwrap();
    std::fs::set_permissions(&empty, PermissionsExt::from_mode(0o755)).unwrap();
    if nix::unistd::access(empty.as_str(), nix::unistd::AccessFlags::X_OK).is_err() {
        // /tmp/ is mounted noexec.
        return;
    }
    let one = |name: &str, path: Option<&str>, expected: Option<Errno>| {
        let child = fork("(execvp-safe)", ForkFlags::DEATHSIG_SIGKILL, || {
            if path.is_some() {
                set_unset_env("PATH", path, true).unwrap();
            }
            execvp_safe(name, &[name.into()]) as i32
        });
        let status =
            pidref_wait_for_terminate_and_check(Some(name), &child, WaitFlags::LOG_ABNORMAL)
                .unwrap();
        assert_eq!(status, expected.map_or(0, |e| e as i32), "{name}");
    };
    one(&empty, None, Some(Errno::ENOEXEC));
    one("test-process-util-empty", Some(&t), Some(Errno::ENOEXEC));
    one("test-process-util-missing", Some(&t), Some(Errno::ENOENT));
    one("true", None, None);
}

#[test]
fn programs_are_spawned_with_all_signals_blocked() {
    if !alone(
        module_path!(),
        "programs_are_spawned_with_all_signals_blocked",
    ) {
        return;
    }
    let sh = find_executable("sh").unwrap();
    let script = "test \"$FOO\" = bar && kill -TERM $$; exit 5";
    let (child, in_cgroup) = posix_spawn_wrapper(
        &sh,
        &strv_new(["sh", "-c", script]),
        &strv_new(["FOO=bar"]),
        None,
    )
    .unwrap();
    assert!(!in_cgroup && child.fd.is_some());
    let status = pidref_wait_for_terminate(&child).unwrap();
    assert_eq!((status.code, status.status), (libc::CLD_EXITED, 5));
    assert_eq!(
        posix_spawn_wrapper("/nonexistent", &strv_new(["x"]), &[], None).err(),
        Some(Errno::ENOENT)
    );
}

#[test]
fn errors_travel_through_a_pipe() {
    if !alone(module_path!(), "errors_travel_through_a_pipe") {
        return;
    }
    for error in [Ok(()), Err(Errno::EXDEV)] {
        let (reader, writer) = std::io::pipe().unwrap();
        let child = fork("(errno)", ForkFlags::DEATHSIG_SIGKILL, || {
            report_errno_and_exit(writer.as_fd(), error)
        });
        drop(writer);
        assert_eq!(read_errno(reader.as_fd()), error);
        let status = pidref_wait_for_terminate(&child).unwrap().status;
        assert_eq!(status, i32::from(error.is_err()));
    }
    for (garbage, expected) in [(&[1][..], Errno::EIO), (&1i32.to_ne_bytes(), Errno::EIO)] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(garbage).unwrap();
        drop(writer);
        assert_eq!(read_errno(reader.as_fd()), Err(expected));
    }
}

#[test]
fn scheduling_policies_have_names() {
    for (policy, name) in SCHED_POLICIES {
        assert_eq!(sched_policy_to_string(*policy), Some(*name));
        assert_eq!(sched_policy_from_string(name), Ok(*policy));
        assert_eq!(sched_policy_from_string(&policy.to_string()), Ok(*policy));
    }
    assert_eq!(sched_policy_to_string_alloc(4711).as_deref(), Ok("4711"));
    assert_eq!(sched_policy_to_string_alloc(-1), Err(Errno::ERANGE));
    for bad in ["nope", "-1", "4294967295"] {
        assert_eq!(sched_policy_from_string(bad), Err(Errno::EINVAL));
    }
    assert_eq!(
        (
            sched_get_priority_min_safe(libc::SCHED_FIFO),
            sched_get_priority_max_safe(libc::SCHED_FIFO)
        ),
        (1, 99),
    );
    assert_eq!(sched_get_priority_max_safe(4711), 0);
    for (code, name) in SIGCHLD_CODES {
        assert_eq!(sigchld_code_to_string(*code), Some(*name));
        assert_eq!(sigchld_code_from_string(name), Some(*code));
    }
}

#[test]
fn prctl_with_an_address_is_not_safe() {
    let mut name = [0u8; 16];
    let address = name.as_mut_ptr() as u64;
    assert_eq!(
        prctl_safe(libc::PR_GET_NAME, address, 0, 0, 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(name, [0; 16]);
    let filter = u64::from(libc::SECCOMP_MODE_FILTER);
    assert_eq!(
        prctl_safe(libc::PR_SET_SECCOMP, filter, address, 0, 0),
        Err(Errno::EINVAL)
    );
    // Without a filter the kernel says what it supports.
    assert_eq!(
        prctl_safe(libc::PR_SET_SECCOMP, filter, 0, 0, 0),
        Err(Errno::EFAULT)
    );
}
