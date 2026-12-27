mod driver;

use std::net::IpAddr;

use driver::*;
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::hostname_util::is_localhost;
use sd_basic::socket_address::socket_ipv6_is_enabled;
use sd_dns::local_addresses::{local_addresses, local_gateways, local_outbounds};

const MODULE: &str = "myhostname";
const HOST_NOT_FOUND: i32 = 1;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn octets(a: IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// The names of `gethostbyname4_r()` and the addresses they have.
fn addresses(outcome: &Outcome) -> Vec<Vec<u8>> {
    match &outcome.host {
        Some(host) => host.addresses.iter().map(|a| a.value.clone()).collect(),
        None => outcome.tuples.iter().map(|t| t.addr.clone()).collect(),
    }
}

#[test]
fn localhost() {
    let v4 = octets(ip("127.0.0.1"));
    let v6 = octets(ip("::1"));
    let ipv6 = socket_ipv6_is_enabled();
    for name in [
        "localhost",
        "LOCALHOST.",
        "foo.localhost",
        "localhost.localdomain",
    ] {
        for (call, o) in exercise(MODULE, &calls_for_name(name)) {
            match call {
                Call::Byname4 { .. } => {
                    assert_eq!((o.status, o.h_errno, o.ttl), (SUCCESS, 0, 0));
                    let mut expected = vec![v4.clone()];
                    expected.extend(ipv6.then(|| v6.clone()));
                    assert_eq!(addresses(&o), expected);
                    assert!(
                        o.tuples
                            .iter()
                            .all(|t| t.name == "localhost" && t.scopeid == 0)
                    );
                }
                Call::Byname3 { af, .. } | Call::Byname2 { af, .. } => match af {
                    libc::AF_UNIX => {
                        assert_eq!((o.status, o.errno), (UNAVAIL, libc::EAFNOSUPPORT));
                    }
                    libc::AF_INET6 if !ipv6 => assert_eq!(o.status, NOTFOUND),
                    libc::AF_INET6 => assert_eq!(addresses(&o), std::slice::from_ref(&v6)),
                    _ => assert_eq!(addresses(&o), std::slice::from_ref(&v4)),
                },
                Call::Byname { inet6, .. } => {
                    let expected = if inet6 && ipv6 { &v6 } else { &v4 };
                    assert_eq!(addresses(&o), std::slice::from_ref(expected));
                }
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn hostname() {
    let hn = gethostname_malloc();
    for name in [hn.clone(), format!("{hn}.")] {
        for (call, o) in exercise(MODULE, &calls_for_name(&name)) {
            let af = match call {
                Call::Byname4 { .. } => libc::AF_UNSPEC,
                Call::Byname3 { af, .. } if af != libc::AF_UNIX => af.max(libc::AF_INET),
                _ => continue,
            };
            if o.status == NOTFOUND {
                assert!(af == libc::AF_INET6 && !socket_ipv6_is_enabled());
                continue;
            }
            assert_eq!(o.status, SUCCESS);
            let expected = local_addresses(None, 0, af).unwrap();
            if !expected.is_empty() && !is_localhost(&hn) {
                let expected: Vec<_> = expected.iter().map(|a| octets(a.address)).collect();
                assert_eq!(addresses(&o), expected);
            }
            if let Some(host) = o.host {
                assert_eq!(host.name.value, hn);
                assert_eq!(host.canonical, Some(hn.clone()));
            }
        }
    }
}

#[test]
fn routes() {
    for (name, expected) in [
        ("_gateway", local_gateways(None, 0, libc::AF_UNSPEC)),
        ("_outbound", local_outbounds(None, 0, libc::AF_UNSPEC)),
    ] {
        let expected: Vec<_> = expected
            .unwrap()
            .iter()
            .map(|a| octets(a.address))
            .collect();
        for (call, o) in exercise(MODULE, &calls_for_name(name)) {
            if let Call::Byname4 { .. } = call {
                let status = if expected.is_empty() {
                    NOTFOUND
                } else {
                    SUCCESS
                };
                assert_eq!((o.status, addresses(&o)), (status, expected.clone()));
                assert!(o.tuples.iter().all(|t| t.name == name));
            }
        }
        exercise(MODULE, &calls_for_name(&format!("{name}.")));
    }
}

#[test]
fn unknown_names() {
    let mut calls = Vec::new();
    for name in [
        "",
        ".",
        "foo_no_such_host",
        "localhost..",
        "_localdnsstub",
        "_localdnsproxy",
        "x_gateway",
        "notlocalhost",
        "localdomain",
    ] {
        calls.extend(calls_for_name(name));
    }
    calls.extend(calls_for_c_name(c"\xff"));
    calls.extend(calls_for_name(&format!("{}..", gethostname_malloc())));
    calls.extend(calls_for_name(&format!("{}x", gethostname_malloc())));
    for (call, o) in exercise(MODULE, &calls) {
        if let Call::Byname3 {
            af: libc::AF_UNIX, ..
        }
        | Call::Byname2 {
            af: libc::AF_UNIX, ..
        } = call
        {
            continue;
        }
        assert_eq!(
            (o.status, o.errno, o.h_errno, o.thread_errno),
            (NOTFOUND, 999, HOST_NOT_FOUND, 77),
            "{call:?}"
        );
    }
}

#[test]
fn reverse() {
    let hn = gethostname_malloc();
    let mut calls = Vec::new();
    for a in [
        "127.0.0.1",
        "127.0.0.2",
        "::1",
        "127.0.0.3",
        "192.0.2.1",
        "2001:db8::1",
        "0.0.0.0",
        "::",
    ] {
        calls.extend(calls_for_address(ip(a)));
    }
    for list in [
        local_addresses(None, 0, libc::AF_UNSPEC),
        local_gateways(None, 0, libc::AF_UNSPEC),
    ] {
        for a in list.unwrap() {
            calls.extend(calls_for_address(a.address));
        }
    }
    for (call, o) in exercise(MODULE, &calls) {
        let Call::Byaddr2 { addr, af } = call else {
            continue;
        };
        if af == libc::AF_UNIX {
            assert_eq!((o.status, o.errno), (UNAVAIL, libc::EAFNOSUPPORT));
        } else if addr.len() == 3 {
            assert_eq!((o.status, o.errno), (UNAVAIL, libc::EINVAL));
        } else if addr == octets(ip("127.0.0.2")) {
            let host = o.host.unwrap();
            assert_eq!(host.name.value, hn);
            assert_eq!(host.addresses[0].value, addr);
        } else if addr == octets(ip("127.0.0.1")) {
            let host = o.host.unwrap();
            assert_eq!(host.name.value, "localhost");
            assert!(host.aliases.is_empty());
        } else if addr == octets(ip("::1")) && socket_ipv6_is_enabled() {
            let host = o.host.unwrap();
            assert_eq!(host.name.value, "localhost");
            assert_eq!(host.aliases[0].value, hn);
        } else if addr == octets(ip("192.0.2.1")) {
            assert_eq!((o.status, o.h_errno), (NOTFOUND, HOST_NOT_FOUND));
        }
    }
}

/// Lets system calls fail with ENOSYS in this thread.
fn filter_syscalls(numbers: &[libc::c_long]) {
    let statement = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    // Offset 0 of `struct seccomp_data` is the number of the call.
    let mut filter = vec![statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0)];
    for (i, n) in numbers.iter().enumerate() {
        filter.push(libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: (numbers.len() - i) as u8,
            jf: 0,
            k: *n as u32,
        });
    }
    filter.push(statement(libc::BPF_RET, libc::SECCOMP_RET_ALLOW));
    filter.push(statement(
        libc::BPF_RET,
        libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
    ));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the program is valid, and the kernel makes a copy of it.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let mode = libc::SECCOMP_MODE_FILTER;
        assert_eq!(
            libc::prctl(libc::PR_SET_SECCOMP, mode, &raw const program),
            0
        );
    }
}

/// The module has to put up with this, see upstream's issue #38582.
#[test]
fn filtered_syscalls() {
    let hn = gethostname_malloc();
    let test = move || {
        filter_syscalls(&[libc::SYS_uname, libc::SYS_rt_sigprocmask]);
        assert!(nix::sys::utsname::uname().is_err());
        let mut calls = Vec::new();
        for name in [
            "localhost",
            "_gateway",
            "_outbound",
            &hn,
            "foo_no_such_host",
        ] {
            calls.extend(calls_for_name(name));
        }
        for a in ["127.0.0.1", "127.0.0.2", "::1", "192.0.2.1"] {
            calls.extend(calls_for_address(ip(a)));
        }
        let results = exercise(MODULE, &calls);
        assert_eq!(results[0].1.status, SUCCESS);
        assert_eq!(addresses(&results[0].1)[0], [127, 0, 0, 1]);
    };
    std::thread::spawn(test).join().unwrap();
}
