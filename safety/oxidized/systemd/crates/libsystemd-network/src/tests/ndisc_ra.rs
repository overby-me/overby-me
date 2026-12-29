//! After upstream's test-ndisc-ra.c.

use fuzz_harness::Target;
use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, USEC_PER_YEAR, Usec};

use super::icmp6_test_util::{DUMMY_LINK_LOCAL, State, TEST_IFINDEX, pair, set_router_fd};
use crate::ndisc_option::{NDiscPrefix, NDiscPrefix64, NDiscRoute};
use crate::sd_ndisc_protocol::*;
use crate::sd_radv::{
    RADV_DEFAULT_PREFERRED_LIFETIME_USEC, RADV_DEFAULT_VALID_LIFETIME_USEC, Radv,
};

const MAC_ADDR: [u8; 6] = [0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53];
const TEST_RDNSS: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0xdead, 0xbeef, 0, 0, 0, 1);

/// Address and length, valid and preferred lifetime in seconds, with 0 for the default, and whether it can be added.
const PREFIXES: [([u16; 4], u8, Usec, Usec, bool); 7] = [
    ([0x2001, 0xdb8, 0xdead, 0xbeef], 64, 500, 440, true),
    ([0x2001, 0xdb8, 0x0b16, 0xd00d], 64, 0, 0, true),
    ([0x2001, 0xdb8, 0x0b16, 0xd00d], 58, 0, 0, false),
    ([0x2001, 0xdb8, 0x0b16, 0xd00d], 120, 0, 0, false),
    ([0x2001, 0xdb8, 0x0b16, 0xd00d], 12, 0, 0, false),
    ([0x2001, 0xdb8, 0xc001, 0x0dad], 48, 0, 0, true),
    ([0x2001, 0xdb8, 0xc001, 0x0dad], 60, 0, 0, false),
];

#[rustfmt::skip]
const ADVERTISEMENT: [u8; 168] = [
    // Router Advertisement, no checksum
    0x86, 0x00, 0x00, 0x00, 0x40, 0xc0, 0x00, 0xb4,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // Source Link Layer Address Option
    0x01, 0x01, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
    // Prefix Information Option
    0x03, 0x04, 0x30, 0xc0, 0x00, 0x00, 0x0e, 0x10,
    0x00, 0x00, 0x07, 0x08, 0x00, 0x00, 0x00, 0x00,
    0x20, 0x01, 0x0d, 0xb8, 0xc0, 0x01, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // Prefix Information Option
    0x03, 0x04, 0x40, 0xc0, 0x00, 0x00, 0x0e, 0x10,
    0x00, 0x00, 0x07, 0x08, 0x00, 0x00, 0x00, 0x00,
    0x20, 0x01, 0x0d, 0xb8, 0x0b, 0x16, 0xd0, 0x0d,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // Prefix Information Option
    0x03, 0x04, 0x40, 0xc0, 0x00, 0x00, 0x01, 0xf4,
    0x00, 0x00, 0x01, 0xb8, 0x00, 0x00, 0x00, 0x00,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // Recursive DNS Server Option
    0x19, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3c,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
    // DNS Search List Option
    0x1f, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3c,
    0x03, 0x6c, 0x61, 0x62, 0x05, 0x69, 0x6e, 0x74,
    0x72, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

fn test_dnssl() -> Vec<String> {
    vec!["lab.intra".into()]
}

#[test]
fn radv() {
    let ra = Radv::<State>::new();
    for ifindex in [0, -1, -2] {
        assert_eq!(ra.set_ifindex(ifindex), Err(Errno::EINVAL));
    }
    ra.set_ifindex(42).unwrap();

    ra.set_router_lifetime(0).unwrap();
    assert_eq!(ra.set_router_lifetime(USEC_INFINITY), Err(Errno::EINVAL));
    assert_eq!(ra.set_router_lifetime(USEC_PER_YEAR), Err(Errno::EINVAL));
    ra.set_router_lifetime(300 * USEC_PER_SEC).unwrap();

    ra.set_preference(SD_NDISC_PREFERENCE_LOW).unwrap();
    ra.set_preference(SD_NDISC_PREFERENCE_MEDIUM).unwrap();
    ra.set_preference(SD_NDISC_PREFERENCE_HIGH).unwrap();
    assert_eq!(ra.set_preference(u8::MAX), Err(Errno::EINVAL));

    ra.set_mac(None).unwrap();
    ra.set_mac(Some(MAC_ADDR)).unwrap();
    ra.unset_mac();

    assert_eq!(ra.set_mtu(0), Err(Errno::EINVAL));
    assert_eq!(ra.set_mtu(1279), Err(Errno::EINVAL));
    ra.set_mtu(1280).unwrap();
    ra.set_mtu(9999).unwrap();
    ra.unset_mtu();

    assert_eq!(
        ra.add_rdnss(&[], 600 * USEC_PER_SEC, USEC_INFINITY),
        Err(Errno::EINVAL)
    );
    ra.add_rdnss(&[TEST_RDNSS], 600 * USEC_PER_SEC, USEC_INFINITY)
        .unwrap();
    ra.add_rdnss(&[TEST_RDNSS], 0, 0).unwrap();
    ra.clear_rdnss();

    assert_eq!(ra.add_dnssl(&[], 0, 0), Err(Errno::EINVAL));
    assert_eq!(
        ra.add_dnssl(&[], 600 * USEC_PER_SEC, USEC_INFINITY),
        Err(Errno::EINVAL)
    );
    ra.add_dnssl(&test_dnssl(), 600 * USEC_PER_SEC, USEC_INFINITY)
        .unwrap();
    ra.add_dnssl(&test_dnssl(), 0, 0).unwrap();
    ra.clear_dnssl();

    ra.set_home_agent(0, 0, 0).unwrap();
    ra.set_home_agent(10, 300 * USEC_PER_SEC, USEC_INFINITY)
        .unwrap();
    ra.unset_home_agent();
}

#[test]
fn needs_event_and_ifindex() {
    let mut m = State::new();
    let ra = Radv::new();
    assert_eq!(ra.start(&mut m), Err(Errno::EINVAL));
    ra.attach_event(0).unwrap();
    assert_eq!(ra.attach_event(0), Err(Errno::EBUSY));
    assert_eq!(ra.start(&mut m), Err(Errno::EINVAL));
    assert_eq!(ra.send(&mut m), Err(Errno::EINVAL));
    ra.set_ifindex(42).unwrap();

    let (ours, theirs) = pair(libc::SOCK_DGRAM);
    set_router_fd(theirs);
    ra.start(&mut m).unwrap();
    ra.start(&mut m).unwrap();
    assert_eq!(ra.set_ifindex(43), Err(Errno::EBUSY));
    m.router_fd = Some(ours);
    // Without the last advertisement.
    ra.free(&mut m);
    assert!(!ra.is_running());
    assert_eq!(m.read(), Err(Errno::EAGAIN));
}

/// Starts it with a socket whose other end is `m.router_fd`.
fn start(m: &mut State) -> Rc<Radv<State>> {
    let (ours, theirs) = pair(libc::SOCK_SEQPACKET);
    set_router_fd(theirs);
    m.router_fd = Some(ours);
    let ra = Radv::new();
    ra.attach_event(0).unwrap();
    ra.set_ifindex(42).unwrap();
    ra.start(m).unwrap();
    ra
}

#[test]
fn ra_ifindex_mismatch() {
    let mut m = State::new();
    let ra = start(&mut m);
    m.run();
    m.read().unwrap();

    TEST_IFINDEX.set(43);
    m.write(&[ND_ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0]);
    m.run();
    assert_eq!(m.read(), Err(Errno::EAGAIN));
    ra.stop(&mut m);
}

#[test]
fn answers_solicitations() {
    let mut m = State::new();
    let ra = start(&mut m);
    m.run();
    m.read().unwrap();

    m.write(b"\x85\0\0\0\0\0\0\0\x01\x01ABC123");
    m.run();
    let answer = m.read().unwrap();
    // The lifetime is 1800 seconds.
    assert_eq!(answer, [0x86, 0, 0, 0, 0, 0, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0]);

    // Neither one of our own, nor what is no solicitation.
    m.write(&[ND_ROUTER_ADVERT, 0, 0, 0, 0, 0, 0, 0]);
    m.run();
    ra.set_link_local_address(Some(DUMMY_LINK_LOCAL)).unwrap();
    m.write(&[ND_ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0]);
    m.run();
    assert_eq!(m.read(), Err(Errno::EAGAIN));

    ra.stop(&mut m);
    assert_eq!(
        m.read().unwrap(),
        [0x86, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    );
}

fn verify_message(buf: &[u8], stopped: bool) {
    for (i, (got, expected)) in buf.iter().zip(&ADVERTISEMENT).enumerate() {
        // On stop, many header fields are zero.
        let expected = if stopped && (4..16).contains(&i) {
            0
        } else {
            *expected
        };
        assert_eq!(*got, expected, "at {i} of {buf:x?}");
    }
}

#[test]
fn ra() {
    let mut m = State::new();
    let (ours, theirs) = pair(libc::SOCK_SEQPACKET);

    let ra = Radv::new();
    ra.attach_event(0).unwrap();
    ra.set_ifindex(42).unwrap();
    ra.set_router_lifetime(180 * USEC_PER_SEC).unwrap();
    ra.set_hop_limit(64);
    ra.set_managed_information(true);
    ra.set_other_information(true);
    ra.set_mac(Some(MAC_ADDR)).unwrap();
    ra.add_rdnss(&[TEST_RDNSS], 60 * USEC_PER_SEC, USEC_INFINITY)
        .unwrap();
    ra.add_dnssl(&test_dnssl(), 60 * USEC_PER_SEC, USEC_INFINITY)
        .unwrap();

    for ([a, b, c, d], prefixlen, valid, preferred, successful) in PREFIXES {
        let or_default = |seconds, default| {
            if seconds > 0 {
                seconds * USEC_PER_SEC
            } else {
                default
            }
        };
        let prefix = NDiscPrefix {
            flags: ND_OPT_PI_FLAG_ONLINK | ND_OPT_PI_FLAG_AUTO,
            prefixlen,
            address: Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0),
            valid_lifetime: or_default(valid, RADV_DEFAULT_VALID_LIFETIME_USEC),
            preferred_lifetime: or_default(preferred, RADV_DEFAULT_PREFERRED_LIFETIME_USEC),
            valid_until: USEC_INFINITY,
            preferred_until: USEC_INFINITY,
        };
        // If it can be added, then also a second time.
        for _ in 0..2 {
            assert_eq!(ra.add_prefix(prefix).is_ok(), successful, "{prefix:?}");
        }
    }

    // The first is an advertisement, the second the one that is sent on stop.
    set_router_fd(ours);
    let ra_ = ra.clone();
    m.watch(move |m| {
        verify_message(&m.read().unwrap(), m.count > 0);
        if m.count > 0 {
            m.exit = true;
            return;
        }
        ra_.stop(m);
        m.count += 1;
    });
    set_router_fd(theirs);
    ra.start(&mut m).unwrap();
    m.run_loop();
}

#[test]
fn header_and_other_options() {
    let mut m = State::new();
    let ra = start(&mut m);
    m.run();
    m.read().unwrap();

    ra.set_preference(SD_NDISC_PREFERENCE_LOW).unwrap();
    ra.set_reachable_time(1234 * USEC_PER_MSEC);
    ra.set_retransmit(USEC_INFINITY);
    ra.set_home_agent(10, 300 * USEC_PER_SEC, USEC_INFINITY)
        .unwrap();
    ra.set_captive_portal("http:").unwrap();
    let (prefix, valid_until) = (Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), USEC_INFINITY);
    ra.add_prefix64(NDiscPrefix64 {
        prefixlen: 96,
        prefix,
        lifetime: 600 * USEC_PER_SEC,
        valid_until,
    })
    .unwrap();
    ra.add_route(NDiscRoute {
        preference: SD_NDISC_PREFERENCE_HIGH,
        prefixlen: 32,
        address: prefix,
        lifetime: USEC_INFINITY,
        valid_until,
    })
    .unwrap();
    ra.send(&mut m).unwrap();
    #[rustfmt::skip]
    assert_eq!(m.read().unwrap(), [
        0x86, 0, 0, 0, 0, 0x38, 7, 8, 0, 0, 0x04, 0xd2, 0xff, 0xff, 0xff, 0xff,
        8, 1, 0, 0, 0, 10, 1, 44,
        24, 2, 32, 8, 0xff, 0xff, 0xff, 0xff, 0, 0x64, 0xff, 0x9b, 0, 0, 0, 0,
        37, 1, b'h', b't', b't', b'p', b':', 0,
        38, 2, 2, 0x58, 0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);

    // RFC 4191, section 2.2: there is no preference without a lifetime.
    ra.set_router_lifetime(0).unwrap();
    ra.unset_home_agent();
    ra.unset_captive_portal();
    ra.remove_prefix64(prefix, 96);
    ra.remove_route(prefix, 32);
    ra.send(&mut m).unwrap();
    assert_eq!(
        m.read().unwrap(),
        [
            0x86, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x04, 0xd2, 0xff, 0xff, 0xff, 0xff
        ]
    );
}

/// The second part of upstream's fuzz-ndisc-rs.c.
#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_ndisc_rs_router() {
    sd_basic::log::fuzz_setup_logging();
    Target::new("fuzz-ndisc-rs").run(|data| {
        let mut m = State::new();
        let ra = start(&mut m);
        ra.set_mac(Some(MAC_ADDR)).unwrap();
        m.write(data);
        for _ in 0..3 {
            sd_event::run(&mut m, 0).unwrap();
        }
        ra.stop(&mut m);
        m.read().unwrap();
    });
}
