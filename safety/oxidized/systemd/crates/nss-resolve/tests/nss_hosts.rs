#[path = "../../nss-myhostname/tests/driver/mod.rs"]
mod driver;

use std::net::IpAddr;

use driver::*;

const MODULE: &str = "resolve";
const NO_RECOVERY: i32 = 3;
const NO_DATA: i32 = 4;

/// What is wrong before resolved is asked.
#[test]
fn invalid_arguments() {
    let mut calls = Vec::new();
    for call in calls_for_name("foo") {
        if let Call::Byname3 { af, .. } | Call::Byname2 { af, .. } = call
            && af == libc::AF_UNIX
        {
            calls.push(call);
        }
    }
    for a in ["192.0.2.1", "2001:db8::1"] {
        for call in calls_for_address(a.parse().unwrap()) {
            if let Call::Byaddr2 { addr, af } | Call::Byaddr { addr, af } = &call
                && (*af == libc::AF_UNIX || addr.len() == 3)
            {
                calls.push(call);
            }
        }
    }
    assert_eq!(calls.len(), 10);
    for (call, o) in exercise(MODULE, &calls) {
        assert_eq!((o.status, o.thread_errno), (UNAVAIL, 77));
        let expected = match call {
            Call::Byname3 { .. } | Call::Byname2 { .. } => (libc::EAFNOSUPPORT, NO_RECOVERY),
            Call::Byaddr2 { af, .. } | Call::Byaddr { af, .. } if af == libc::AF_UNIX => {
                (libc::EAFNOSUPPORT, NO_DATA)
            }
            _ => (libc::EINVAL, NO_RECOVERY),
        };
        assert_eq!((o.errno, o.h_errno), expected);
    }
}

/// Looks up the names and addresses in `$NSS_RESOLVE_LOOKUPS`.
#[test]
#[ignore = "for a sandbox in which something harmless listens on the socket of resolved"]
fn lookups() {
    let lookups = std::env::var("NSS_RESOLVE_LOOKUPS").expect("$NSS_RESOLVE_LOOKUPS is needed");
    for lookup in lookups.split(' ') {
        let calls = match lookup.parse::<IpAddr>() {
            Ok(a) => calls_for_address(a),
            Err(_) => calls_for_name(lookup),
        };
        let max = std::env::var("NSS_BUFSIZE_MAX").map_or(512, |s| s.parse().unwrap());
        for (call, o) in exercise_sizes(MODULE, &calls, max) {
            println!("{call:?}: {o:?}");
        }
    }
}
