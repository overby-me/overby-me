use super::*;

#[path = "alone.rs"]
mod alone;
use alone::alone;

#[test]
fn signal_names_convert_both_ways() {
    let (min, max) = (libc::SIGRTMIN(), libc::SIGRTMAX());
    // SIGRTMIN+0 to SIGRTMIN+29 are used unconditionally.
    assert!(max - min >= 29);
    for signo in (1..32).chain(min..=max) {
        let name = signal_to_string(signo);
        assert_eq!(signal_from_string(&name), Ok(signo));
        assert_eq!(signal_from_string(&format!("SIG{name}")), Ok(signo));
    }
    assert_eq!(signal_to_string(libc::SIGHUP), "HUP");
    assert_eq!(signal_to_string(min + 3), "RTMIN+3");
}

#[test]
fn signal_from_string_vectors() {
    let (min, max) = (libc::SIGRTMIN(), libc::SIGRTMAX());
    let one = |s: &str, expected| {
        assert_eq!(signal_from_string(s), expected, "{s}");
        assert_eq!(signal_from_string(&format!("SIG{s}")), expected, "SIG{s}");
    };
    one(&format!("RTMIN+{}", max - min), Ok(max));
    one(&format!("RTMIN+{}", i32::MAX), Err(Errno::ERANGE));
    one(&format!("RTMAX-{}", max - min), Ok(min));
    one(&format!("RTMAX-{}", i32::MAX), Err(Errno::ERANGE));
    one("RTMIN", Ok(min));
    one("RTMAX", Ok(max));
    one("", Err(Errno::EINVAL));
    one("hup", Err(Errno::EINVAL));
    one("HOGEHOGE", Err(Errno::EINVAL));
    one("RTMIN-5", Err(Errno::EINVAL));
    one("RTMIN-    5", Err(Errno::EINVAL));
    one("RTMIN    -5", Err(Errno::EINVAL));
    one("RTMIN+    5", Err(Errno::EINVAL));
    one("RTMIN    +5", Err(Errno::EINVAL));
    one("RTMIN+100", Err(Errno::ERANGE));
    one("RTMIN+-3", Err(Errno::EINVAL));
    one("RTMIN++3", Err(Errno::EINVAL));
    one("RTMIN+HUP", Err(Errno::EINVAL));
    one("RTMIN3", Err(Errno::EINVAL));
    one("RTMAX+5", Err(Errno::EINVAL));
    one("RTMAX+    5", Err(Errno::EINVAL));
    one("RTMAX    +5", Err(Errno::EINVAL));
    one("RTMAX-    5", Err(Errno::EINVAL));
    one("RTMAX    -5", Err(Errno::EINVAL));
    one("RTMAX-100", Err(Errno::ERANGE));
    one("RTMAX-+3", Err(Errno::EINVAL));
    one("RTMAX--3", Err(Errno::EINVAL));
    one("RTMAX-HUP", Err(Errno::EINVAL));

    for (s, expected) in [
        ("3", Ok(3)),
        ("+5", Ok(5)),
        ("  +5", Ok(5)),
        ("10000", Err(Errno::ERANGE)),
        ("-2", Err(Errno::ERANGE)),
    ] {
        assert_eq!(signal_from_string(s), expected, "{s}");
        assert_eq!(
            signal_from_string(&format!("SIG{s}")),
            Err(Errno::EINVAL),
            "SIG{s}"
        );
    }
}

#[test]
fn signal_code_to_string_vectors() {
    for (signo, code, name) in [
        (libc::SIGSEGV, 1, Some("SEGV_MAPERR")),
        (libc::SIGILL, 1, Some("ILL_ILLOPC")),
        (libc::SIGCHLD, libc::CLD_CONTINUED, Some("CLD_CONTINUED")),
        (libc::SIGABRT, libc::SI_TKILL, Some("SI_TKILL")),
        (libc::SIGABRT, libc::SI_USER, Some("SI_USER")),
        (libc::SIGABRT, 0x80, Some("SI_KERNEL")),
        (libc::SIGSYS, 1, Some("SYS_SECCOMP")),
        (libc::SIGABRT, 99, None),
        (libc::SIGFPE, 9, None),
    ] {
        assert_eq!(signal_code_to_string(signo, code), name);
    }
}

#[test]
fn blocked_signals_are_unblocked_at_the_end_of_the_scope() {
    let blocked =
        || [libc::SIGUSR1, libc::SIGALRM, libc::SIGVTALRM].map(|s| signal_is_blocked(s).unwrap());
    assert_eq!(blocked(), [false, false, false]);
    {
        let _block = BlockSignals::new(&[libc::SIGUSR1, libc::SIGVTALRM]).unwrap();
        assert_eq!(blocked(), [true, false, true]);
    }
    assert_eq!(blocked(), [false, false, false]);
}

#[test]
fn dispositions_are_changed_for_the_whole_process() {
    if !alone(
        module_path!(),
        "dispositions_are_changed_for_the_whole_process",
    ) {
        return;
    }
    let signals = [
        libc::SIGINT,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGTERM,
        libc::SIGPIPE,
    ];
    // SAFETY: plain system call, to ourselves.
    let kill = |sig| assert_eq!(unsafe { libc::kill(libc::getpid(), sig) }, 0);
    ignore_signals(&signals).unwrap();
    signals.into_iter().for_each(kill);
    nop_signals(&signals).unwrap();
    signals.into_iter().for_each(kill);
    // Zeroes are skipped, and the first error is reported after all signals were processed.
    assert_eq!(
        ignore_signals(&[0, libc::SIGKILL, libc::SIGHUP]),
        Err(Errno::EINVAL)
    );
    kill(libc::SIGHUP);

    assert_eq!(autoreaping_enabled(), Ok(false));
    ignore_signals(&[libc::SIGCHLD]).unwrap();
    assert_eq!(autoreaping_enabled(), Ok(true));
    reset_all_signal_handlers().unwrap();
    assert_eq!(autoreaping_enabled(), Ok(false));

    sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGUSR1]).unwrap();
    reset_signal_mask().unwrap();
    assert_eq!(signal_is_blocked(libc::SIGUSR1), Ok(false));
}

/// raise() signals the calling thread only, so other tests are not disturbed.
#[test]
fn pop_pending_signal_takes_one_at_a_time() {
    let (usr1, usr2) = (libc::SIGUSR1, libc::SIGUSR2);
    // SAFETY: plain system call.
    let raise = |sig| assert_eq!(unsafe { libc::raise(sig) }, 0);
    assert_eq!(pop_pending_signal(&[usr1]), Ok(None));

    let _block = BlockSignals::new(&[usr1, usr2]).unwrap();
    assert_eq!(pop_pending_signal(&[usr1, usr2]), Ok(None));
    raise(usr1);
    assert_eq!(pop_pending_signal(&[usr2]), Ok(None));
    assert_eq!(pop_pending_signal(&[usr1]), Ok(Some(usr1)));
    assert_eq!(pop_pending_signal(&[usr1]), Ok(None));

    raise(usr1);
    raise(usr2);
    assert_eq!(pop_pending_signal(&[usr1, usr2]), Ok(Some(usr1)));
    assert_eq!(pop_pending_signal(&[usr1, usr2]), Ok(Some(usr2)));
    assert_eq!(pop_pending_signal(&[usr1, usr2]), Ok(None));
}
