//! `src/test/test-nss-users.c`, with what is expected of the answers.
//!
//! What is not ignored asks no service, so it is the same on every machine.

// It loads the module as glibc does.
#![cfg(not(libc_in_rust))]

mod driver;

use std::ffi::{CStr, CString};

use driver::*;

fn calls(names: &[&CStr], ids: &[u32]) -> Vec<Call> {
    let by_name = names.iter().flat_map(|n| calls_for_name(n));
    by_name
        .chain(ids.iter().flat_map(|i| calls_for_id(*i)))
        .collect()
}

/// All sizes up to `max` and a large one, both kinds of `errnop`, and some places that are not aligned.
fn setups(max: usize) -> impl Iterator<Item = Setup> {
    (0..=max).chain([4096, 100_000]).flat_map(|bufsize| {
        let setup = |(offset, errnop_is_errno)| Setup {
            bufsize,
            offset,
            errnop_is_errno,
        };
        [(0, false), (0, true), (1, false), (4, false)].map(setup)
    })
}

/// Makes the calls in every way, and returns the answers for a buffer that is large enough.
fn exercise(calls: &[Call], max: usize) -> Vec<(Call, Outcome)> {
    let ours = Module::ours();
    let reference = Module::reference();
    let mut memory = Memory::new();
    let mut comparison = Comparison::default();
    let mut overflows = 0;
    let mut results = Vec::new();
    for call in calls {
        let large = ours.call(&mut memory, call, LARGE);
        // Without a record the size of the buffer does not matter.
        let max = if large.status == SUCCESS { max } else { 0 };
        for setup in setups(max) {
            let o = ours.call(&mut memory, call, setup);
            assert!(!o.overflow(setup), "{call:?} {setup:?}");
            // Either it is too small or it does not matter.
            if o.status == TRYAGAIN {
                assert!(
                    o.buffer_untouched() || setup.offset != 0,
                    "{call:?} {setup:?}"
                );
            } else {
                assert_eq!(o.status, large.status, "{call:?} {setup:?}");
            }
            if let Some(reference) = &reference {
                let r = reference.call(&mut memory, call, setup);
                if r.overflow(setup) {
                    // C expects an aligned buffer.
                    assert!(setup.offset != 0);
                    overflows += 1;
                    continue;
                }
                comparison.check((call, setup), &o, &r);
            }
        }
        results.push((call.clone(), large));
    }
    if reference.is_some() {
        if overflows > 0 {
            eprintln!(
                "calls in which the reference writes over the end of an unaligned buffer: {overflows}"
            );
        }
        comparison.finish("calls");
    }
    results
}

fn strings(o: &Outcome) -> Vec<&str> {
    o.record
        .as_ref()
        .unwrap()
        .strings
        .iter()
        .map(|(_, s)| s.as_str())
        .collect()
}

/// We make these up without asking anybody.
#[test]
fn root_and_nobody() {
    let results = exercise(&calls(&[c"root", c"nobody"], &[0, 65534]), 80);
    for (call, o) in &results {
        assert_eq!(
            (o.status, o.errno, o.thread_errno),
            (SUCCESS, 999, 77),
            "{call:?}"
        );
        let r = o.record.as_ref().unwrap();
        let root = strings(o)[0] == "root";
        match call {
            Call::Getpwnam(_) | Call::Getpwuid(_) if root => {
                assert_eq!(strings(o)[..4], ["root", "x", "Super User", "/root"]);
                assert_eq!(r.numbers, [0, 0]);
            }
            Call::Getpwnam(_) | Call::Getpwuid(_) => {
                assert_eq!(
                    strings(o)[..4],
                    ["nobody", "!*", "Kernel Overflow User", "/"]
                );
                assert!(strings(o)[4].ends_with("nologin"));
                assert_eq!(r.numbers, [65534, 65534]);
            }
            Call::Getspnam(_) => {
                assert_eq!(strings(o)[1], "!*");
                assert_eq!(r.numbers, [-1; 7]);
            }
            Call::Getgrnam(_) | Call::Getgrgid(_) => {
                assert_eq!(strings(o)[1], if root { "x" } else { "!*" });
                assert_eq!(r.numbers, [if root { 0 } else { 65534 }]);
                assert!(r.lists[0].1.is_empty());
            }
            Call::Getsgnam(_) => {
                assert_eq!(strings(o)[1], "!*");
                assert!(r.lists.iter().all(|l| l.1.is_empty()));
            }
        }
    }
    assert_eq!(results.len(), 12);
}

#[test]
fn too_small() {
    let mut memory = Memory::new();
    for m in [Some(Module::ours()), Module::reference()].iter().flatten() {
        for (call, size) in [
            (Call::Getspnam as fn(_) -> _, 8),
            (Call::Getgrnam, 16),
            (Call::Getsgnam, 24),
        ] {
            let mut errors = |bufsize, errnop_is_errno| {
                let o = m.call(
                    &mut memory,
                    &call(c"root".to_owned()),
                    Setup {
                        bufsize,
                        offset: 0,
                        errnop_is_errno,
                    },
                );
                (o.status, o.errno, o.thread_errno)
            };
            assert_eq!(errors(size, false), (SUCCESS, 999, 77));
            assert_eq!(errors(size - 1, false), (TRYAGAIN, libc::ERANGE, 77));
            // The old value of errno comes back over the error, which is what glibc sees.
            assert_eq!(errors(size - 1, true), (TRYAGAIN, 77, 77));
        }
    }
}

/// Nobody is asked about these either.
#[test]
fn invalid() {
    let long = CString::new("x".repeat(300)).unwrap();
    let names: [&CStr; 10] = [
        c"",
        c"0",
        c"4711",
        c"-1",
        c"a:b",
        c"a/b",
        c" a",
        c"a\nb",
        c"\xff\xfe",
        &long,
    ];
    for (call, o) in exercise(&calls(&names, &[u32::MAX, 0xffff]), 2) {
        assert_eq!(
            (o.status, o.errno, o.thread_errno),
            (NOTFOUND, 999, 77),
            "{call:?}"
        );
        assert!(o.record.is_none() && o.buffer_untouched());
    }
}

/// Without `setpwent()` there is no list to go through, and after the end neither.
#[test]
fn lists_that_were_not_started() {
    let modules = [Some(Module::ours()), Module::reference()];
    let mut memory = Memory::new();
    for m in modules.iter().flatten() {
        for which in LISTS {
            for _ in 0..2 {
                let o = m.next(&mut memory, which, LARGE);
                assert_eq!(
                    (o.status, o.errno, o.thread_errno),
                    (UNAVAIL, libc::EHOSTDOWN, 77)
                );
                assert_eq!(m.end(which), SUCCESS);
            }
        }
    }
}

/// The two users that are never added to a group, and names that cannot exist.
#[test]
fn no_groups() {
    for m in [Some(Module::ours()), Module::reference()].iter().flatten() {
        for name in [c"root", c"nobody", c"", c"a:b", c"\xff"] {
            let o = m.initgroups(name, 0, 1, 1, -1);
            assert_eq!(
                (o.status, o.errno, o.thread_errno),
                (NOTFOUND, 999, 77),
                "{name:?}"
            );
            assert_eq!((o.size, o.list), (1, vec![1000]));
        }
    }
}

#[test]
fn block() {
    for m in [Some(Module::ours()), Module::reference()].iter().flatten() {
        // SAFETY: they have no conditions.
        let (block, is_blocked) = (|b| unsafe { (m.block)(b) }, || unsafe { (m.is_blocked)() });
        assert!(!is_blocked());
        assert_eq!(block(false), -libc::EOVERFLOW);
        assert_eq!([block(true), block(true), block(true)], [1; 3]);
        assert!(is_blocked());

        let mut memory = Memory::new();
        // These would ask services otherwise, for which there is no need of one here.
        for call in calls(&[c"foo_no_such_user"], &[4711]) {
            let o = m.call(&mut memory, &call, LARGE);
            assert_eq!((o.status, o.errno, o.thread_errno), (NOTFOUND, 999, 77));
        }
        assert_eq!(
            m.initgroups(c"foo_no_such_user", 0, 1, 1, -1).status,
            NOTFOUND
        );
        for which in LISTS {
            assert_eq!(m.set(which), NOTFOUND);
            assert_eq!(m.next(&mut memory, which, LARGE).status, NOTFOUND);
            assert_eq!(m.end(which), SUCCESS);
        }
        // We know these without anybody's help.
        assert_eq!(
            m.call(&mut memory, &Call::Getpwuid(0), LARGE).status,
            SUCCESS
        );

        std::thread::scope(|s| {
            // SAFETY: as above.
            let other = s.spawn(|| unsafe { (m.is_blocked)() });
            assert!(!other.join().unwrap(), "only the thread that asked for it");
        });
        assert_eq!([block(false), block(false)], [0; 2]);
        assert!(is_blocked());
        assert_eq!(block(false), 0);
        assert!(!is_blocked());
        assert_eq!(block(false), -libc::EOVERFLOW);
    }
}

fn words(variable: &str) -> Vec<String> {
    let v = std::env::var(variable).unwrap_or_default();
    v.split_whitespace().map(str::to_owned).collect()
}

/// Everything about the names in `$NSS_NAMES` and the IDs in `$NSS_IDS`, and all lists.
#[test]
#[ignore = "for a sandbox with services and files to ask"]
fn everything() {
    let names: Vec<CString> = words("NSS_NAMES")
        .into_iter()
        .map(|n| CString::new(n).unwrap())
        .collect();
    let names: Vec<&CStr> = names.iter().map(CString::as_c_str).collect();
    let ids: Vec<u32> = words("NSS_IDS")
        .iter()
        .map(|i| i.parse().unwrap())
        .collect();
    let max = std::env::var("NSS_BUFSIZE_MAX").map_or(0, |s| s.parse().unwrap());
    for (call, o) in exercise(&calls(&names, &ids), max) {
        println!("{call:?}: {o:?}");
    }

    let ours = Module::ours();
    let reference = Module::reference();
    let mut memory = Memory::new();
    let mut comparison = Comparison::default();
    let mut interleaved = 0;
    let sizes: Vec<usize> = (0..=max).step_by(7).chain([4096]).collect();
    for which in LISTS {
        for (i, bufsize) in sizes.iter().enumerate() {
            let setup = Setup {
                bufsize: *bufsize,
                offset: 0,
                errnop_is_errno: i % 2 == 0,
            };
            let mut a = ours.enumerate(&mut memory, which, setup);
            if let Some(reference) = &reference {
                let mut b = reference.enumerate(&mut memory, which, setup);
                // Which of several services is faster decides about the order.
                if a.1 != b.1 {
                    interleaved += 1;
                    a.1.sort_by_key(|o| format!("{o:?}"));
                    b.1.sort_by_key(|o| format!("{o:?}"));
                }
                comparison.check((which, setup), &a, &b);
            }
            if *bufsize == 4096 {
                a.1.iter().for_each(|o| println!("{which:?}: {o:?}"));
            }
        }
    }
    for name in &names {
        for (gid, start, size, limit) in [
            (4711, 1, 1, -1),
            (4711, 1, 16, -1),
            (4711, 1, 1, 2),
            (4711, 1, 1, 3),
            (4711, 2, 2, 2),
            (100, 3, 4, 0),
            (4711, 0, 1, 5),
        ] {
            let a = ours.initgroups(name, gid, start, size, limit);
            println!("initgroups {name:?} {gid} {start} {size} {limit}: {a:?}");
            if let Some(reference) = &reference {
                let b = reference.initgroups(name, gid, start, size, limit);
                comparison.check((name, gid, start, size, limit), &a, &b);
            }
        }
    }
    if reference.is_some() {
        eprintln!("lists in another order: {interleaved}");
        comparison.finish("lists");
    }
}

/// Lookups and lists from many threads at once. Together they see every record of a list once.
#[test]
#[ignore = "for a sandbox with services and files to ask"]
fn threads() {
    const THREADS: usize = 8;
    let ours = Module::ours();
    let names: Vec<CString> = words("NSS_NAMES")
        .into_iter()
        .map(|n| CString::new(n).unwrap())
        .collect();
    let calls: Vec<Call> = names.iter().flat_map(|n| calls_for_name(n)).collect();
    let answers = |memory: &mut Memory| -> Vec<_> {
        let status = |c| ours.call(memory, c, LARGE);
        calls
            .iter()
            .map(status)
            .map(|o| (o.status, o.errno, o.record.map(|r| r.numbers)))
            .collect()
    };
    let mut memory = Memory::new();
    let expected = answers(&mut memory);
    for which in LISTS {
        let (_, list) = ours.enumerate(&mut memory, which, LARGE);
        let names_of = |l: &[Outcome]| {
            l.iter()
                .filter(|o| o.record.is_some())
                .map(|o| strings(o)[0].to_owned())
                .collect::<Vec<_>>()
        };
        let mut alone = names_of(&list);
        ours.set(which);
        let mut together: Vec<String> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        let mut memory = Memory::new();
                        assert_eq!(answers(&mut memory), expected);
                        let next = std::iter::repeat_with(|| ours.next(&mut memory, which, LARGE));
                        names_of(&next.take_while(|o| o.status == SUCCESS).collect::<Vec<_>>())
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        ours.end(which);
        alone.sort();
        together.sort();
        assert_eq!(alone, together, "{which:?}");
        println!("{which:?}: {} records", alone.len());
    }
}

/// Programs look up users in threads with little memory, too. Ends with a signal if `$NSS_STACK` bytes are not enough.
#[test]
#[ignore = "for a sandbox with services and files to ask"]
fn small_stack() {
    let size = std::env::var("NSS_STACK").unwrap().parse().unwrap();
    let ours = Module::ours();
    let names: Vec<CString> = words("NSS_NAMES")
        .into_iter()
        .map(|n| CString::new(n).unwrap())
        .collect();
    let mut memory = Memory::new();
    // The first call does more, which another thread could have done.
    ours.call(&mut memory, &Call::Getpwuid(0), LARGE);
    let f = || {
        for call in names.iter().flat_map(|n| calls_for_name(n)) {
            ours.call(&mut memory, &call, LARGE);
        }
        for name in &names {
            ours.initgroups(name, 4711, 1, 1, -1);
        }
        for which in LISTS {
            ours.enumerate(&mut memory, which, LARGE);
        }
    };
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(size)
            .spawn_scoped(s, f)
            .unwrap()
            .join()
            .unwrap()
    });
}
