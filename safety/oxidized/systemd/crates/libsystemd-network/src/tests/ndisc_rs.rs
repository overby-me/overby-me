//! After upstream's test-ndisc-rs.c.

use fuzz_harness::Target;
use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::time::{TripleTimestamp, USEC_PER_SEC, Usec};
use sd_event::Enabled;

use super::icmp6_test_util::{DUMMY_LINK_LOCAL, State, TEST_IFINDEX, take_router_fd};
use crate::icmp6_packet::Icmp6Packet;
use crate::sd_ndisc::{
    NDISC_MAX_ROUTER_SOLICITATION_INTERVAL, NDISC_ROUTER_SOLICITATION_INTERVAL, NDisc, NDiscEvent,
};
use crate::sd_ndisc_neighbor::NDiscNeighbor;
use crate::sd_ndisc_protocol::*;
use crate::sd_ndisc_redirect::NDiscRedirect;
use crate::sd_ndisc_router::{NDiscRouter, ndisc_router_flags_to_string};

const MAC_ADDR: EtherAddr = *b"ABC123";

fn make_packet(raw: &[u8]) -> Rc<Icmp6Packet> {
    Rc::new(Icmp6Packet::new(
        42,
        DUMMY_LINK_LOCAL,
        TripleTimestamp::now(),
        raw.to_vec(),
    ))
}

#[test]
fn parse_rejects_nonzero_code() {
    let nd = NDisc::<State>::new();
    let packet = |icmp6_type, size| {
        let mut raw = vec![0; size];
        (raw[0], raw[1]) = (icmp6_type, 1);
        make_packet(&raw)
    };
    assert_eq!(
        NDiscRouter::parse(&nd, packet(ND_ROUTER_ADVERT, 16)).err(),
        Some(Errno::EBADMSG)
    );
    assert_eq!(
        NDiscNeighbor::parse(&nd, packet(ND_NEIGHBOR_ADVERT, 24)).err(),
        Some(Errno::EBADMSG)
    );
    assert_eq!(
        NDiscRedirect::parse(&nd, packet(ND_REDIRECT, 40)).err(),
        Some(Errno::EBADMSG)
    );
}

#[rustfmt::skip]
const RA_HEAD: [u8; 72] = [
    // struct nd_router_advert
    0x86, 0x00, 0x00, 0x00, 0x40, 0xc0, 0x00, 0xb4,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // type = 0x03 (SD_NDISC_OPTION_PREFIX_INFORMATION), length = 32
    0x03, 0x04, 0x40, 0xc0, 0x00, 0x00, 0x01, 0xf4,
    0x00, 0x00, 0x01, 0xb8, 0x00, 0x00, 0x00, 0x00,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // type = 0x19 (SD_NDISC_OPTION_RDNSS), length = 24
    0x19, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3c,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
];

#[rustfmt::skip]
const RA_DNSSL: [u8; 24] = [
    // type = 0x1f (SD_NDISC_OPTION_DNSSL), length = 24
    0x1f, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3c,
    0x03, 0x6c, 0x61, 0x62, 0x05, 0x69, 0x6e, 0x74,
    0x72, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[rustfmt::skip]
const RA_INVALID_DNSSL: [u8; 112] = [
    // type = 0x1f (SD_NDISC_OPTION_DNSSL), length = 112
    0x1f, 0x0e, 0xee, 0x68, 0xb0, 0xf4, 0x36, 0x39,
    0x2c, 0xbc, 0x0b, 0xbc, 0xa9, 0x97, 0x71, 0x37,
    0xad, 0x86, 0x80, 0x14, 0x2e, 0x58, 0xaa, 0x8a,
    0xb7, 0xa1, 0xbe, 0x91, 0x59, 0x00, 0xc4, 0xe8,
    0xdd, 0xd8, 0x6d, 0xe5, 0x4a, 0x7a, 0x71, 0x42,
    0x74, 0x45, 0x9e, 0x2e, 0xfd, 0x9d, 0x71, 0x1d,
    0xd0, 0xc0, 0x54, 0x0c, 0x4d, 0x1f, 0xbf, 0x90,
    0xd9, 0x79, 0x58, 0xc0, 0x1d, 0xa3, 0x39, 0xcf,
    0xb8, 0xec, 0xd2, 0xe4, 0xcd, 0xb6, 0x13, 0x2f,
    0xc0, 0x46, 0xe8, 0x07, 0x3f, 0xaa, 0x28, 0xa5,
    0x23, 0xf1, 0xf0, 0xca, 0xd3, 0x19, 0x3f, 0xfa,
    0x6c, 0x7c, 0xec, 0x1b, 0xcf, 0x71, 0xeb, 0xba,
    0x68, 0x1b, 0x8e, 0x7d, 0x93, 0x7e, 0x0b, 0x9f,
    0xdb, 0x12, 0x9c, 0x75, 0x22, 0x5f, 0x12, 0x00,
];

/// It is not that invalid, only unusual: three labels with any bytes.
const INVALID_DOMAIN: &str = concat!(
    "\\188\\011\\188\\169\\151q7\\173\\134\\128\\020\\.X\\170\\138\\183\\161\\190\\145Y\\000\\196\\232\\221\\216m\\229JzqBtE\\158\\.\\253\\157q\\029\\208\\192T\\012M.",
    "\\191\\144\\217yX\\192\\029\\1639\\207\\184\\236\\210\\228\\205\\182\\019\\047\\192F\\232\\007\\063\\170\\040\\165\\035\\241\\240\\202\\211.",
    "\\063\\250l\\124\\236\\027\\207q\\235\\186h\\027\\142\\125\\147\\126\\011\\159\\219\\018\\156u\\034_\\018"
);

#[rustfmt::skip]
const RA_TAIL: [u8; 16] = [
    // type = 0x01 (SD_NDISC_OPTION_SOURCE_LL_ADDRESS), length = 8
    0x01, 0x01, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
    // type = 0x1a (SD_NDISC_OPTION_FLAGS_EXTENSION), length = 8
    0x1a, 0x01, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
];

fn send_ra(m: &State, dnssl: &[u8], flags: u8) {
    let mut advertisement = [&RA_HEAD, dnssl, &RA_TAIL].concat();
    advertisement[5] = flags;
    m.write(&advertisement);
}

/// Upstream's `router_dump()` prints these.
fn router_check(rt: &NDiscRouter, dnssl: &[u8]) {
    assert_eq!(rt.get_sender_address(), Ok(DUMMY_LINK_LOCAL));
    let t = rt.get_timestamp(libc::CLOCK_REALTIME).unwrap();
    rt.get_timestamp(libc::CLOCK_MONOTONIC).unwrap();
    assert_eq!(
        rt.get_timestamp(libc::CLOCK_PROCESS_CPUTIME_ID),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(rt.get_hop_limit(), 64);
    assert_eq!(
        rt.get_flags() & 0x00ff_ffff_ffff_ff00,
        0x0066_5544_3322_1100
    );
    assert_eq!(rt.get_preference(), SD_NDISC_PREFERENCE_MEDIUM);
    assert_eq!(rt.get_lifetime(), 180 * USEC_PER_SEC);
    assert_eq!(
        rt.get_lifetime_timestamp(libc::CLOCK_REALTIME),
        Ok(t + 180 * USEC_PER_SEC)
    );
    assert_eq!(
        (rt.get_reachable_time(), rt.get_retransmission_time()),
        (0, 0)
    );
    assert_eq!(rt.get_mtu(), Err(Errno::ENODATA));
    assert_eq!(rt.get_captive_portal(), Err(Errno::ENODATA));
    assert_eq!(
        rt.get_sender_mac(),
        Ok([0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53])
    );

    let mut types = Vec::new();
    let mut more = rt.option_rewind();
    while more {
        let option_type = rt.option_get_type().unwrap();
        types.push(option_type);
        let raw = rt.option_get_raw().unwrap();
        assert_eq!((raw[0], raw.len()), (option_type, usize::from(raw[1]) * 8));
        match option_type {
            SD_NDISC_OPTION_SOURCE_LL_ADDRESS => {
                assert_eq!(raw[2..], [0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53])
            }
            SD_NDISC_OPTION_PREFIX_INFORMATION => {
                assert_eq!(rt.prefix_get_valid_lifetime(), Ok(500 * USEC_PER_SEC));
                let valid_until = rt.prefix_get_valid_lifetime_timestamp(libc::CLOCK_REALTIME);
                assert_eq!(valid_until, Ok(t + 500 * USEC_PER_SEC));
                assert_eq!(rt.prefix_get_preferred_lifetime(), Ok(440 * USEC_PER_SEC));
                let preferred_until =
                    rt.prefix_get_preferred_lifetime_timestamp(libc::CLOCK_REALTIME);
                assert_eq!(preferred_until, Ok(t + 440 * USEC_PER_SEC));
                assert_eq!(
                    rt.prefix_get_flags(),
                    Ok(ND_OPT_PI_FLAG_ONLINK | ND_OPT_PI_FLAG_AUTO)
                );
                assert_eq!(rt.prefix_get_prefixlen(), Ok(64));
                assert_eq!(
                    rt.prefix_get_address(),
                    Ok("2001:db8:dead:beef::".parse().unwrap())
                );
                assert_eq!(rt.rdnss_get_lifetime(), Err(Errno::EMEDIUMTYPE));
            }
            SD_NDISC_OPTION_RDNSS => {
                let addresses: [Ipv6Addr; 1] = ["2001:db8:dead:beef::1".parse().unwrap()];
                assert_eq!(rt.rdnss_get_addresses(), Ok(&addresses[..]));
                assert_eq!(rt.rdnss_get_lifetime(), Ok(60 * USEC_PER_SEC));
                assert_eq!(
                    rt.rdnss_get_lifetime_timestamp(libc::CLOCK_REALTIME),
                    Ok(t + 60 * USEC_PER_SEC)
                );
            }
            SD_NDISC_OPTION_DNSSL => {
                let (domain, lifetime) = if dnssl == RA_DNSSL {
                    ("lab.intra", 60 * USEC_PER_SEC)
                } else {
                    (INVALID_DOMAIN, 0xb0f4_3639 * USEC_PER_SEC)
                };
                assert_eq!(rt.dnssl_get_domains(), Ok(&[domain.to_string()][..]));
                assert_eq!(rt.dnssl_get_lifetime(), Ok(lifetime));
                assert_eq!(
                    rt.dnssl_get_lifetime_timestamp(libc::CLOCK_REALTIME),
                    Ok(t + lifetime)
                );
            }
            SD_NDISC_OPTION_FLAGS_EXTENSION => {}
            t => panic!("option {t}"),
        }
        more = rt.option_next();
    }
    assert_eq!(rt.option_get_type(), Err(Errno::ENODATA));
    assert!(!rt.option_next());
    assert_eq!(types, [3, 25, 31, 1, 26]);
}

/// Sends further advertisements, until there was one with each of the flags.
fn set_callback_ra(nd: &NDisc<State>, dnssl: &'static [u8]) {
    nd.set_callback(Some(Rc::new(move |m, _, event| {
        const FLAGS: [u8; 5] = [0, 0, 0, ND_RA_FLAG_OTHER, ND_RA_FLAG_MANAGED];
        let NDiscEvent::Router(rt) = event else {
            return;
        };
        router_check(&rt, dnssl);
        assert_eq!(rt.get_flags() & 0xff, u64::from(FLAGS[m.count]));
        m.count += 1;
        match FLAGS.get(m.count) {
            Some(flags) => send_ra(m, dnssl, *flags),
            None => m.exit = true,
        }
    })));
}

fn set_callback_count(nd: &NDisc<State>) {
    nd.set_callback(Some(Rc::new(|m, _, event| {
        if matches!(event, NDiscEvent::Router(_)) {
            m.count += 1;
        }
    })));
}

fn new_ndisc() -> Rc<NDisc<State>> {
    let nd = NDisc::new();
    nd.attach_event(0).unwrap();
    nd.set_ifindex(42).unwrap();
    nd.set_mac(Some(MAC_ADDR));
    nd
}

const RS: &[u8] = b"\x85\0\0\0\0\0\0\0\x01\x01ABC123";

#[test]
fn needs_event_and_ifindex() {
    let mut m = State::new();
    let nd = NDisc::new();
    assert_eq!(nd.set_ifindex(0), Err(Errno::EINVAL));
    assert_eq!(nd.start(&mut m), Err(Errno::EINVAL));
    nd.attach_event(0).unwrap();
    assert_eq!(nd.attach_event(0), Err(Errno::EBUSY));
    assert_eq!(nd.start(&mut m), Err(Errno::EINVAL));
    nd.set_ifindex(42).unwrap();
    assert_eq!(nd.start(&mut m), Ok(true));
    assert_eq!(nd.set_ifindex(43), Err(Errno::EBUSY));
    assert_eq!(nd.detach_event(), Err(Errno::EBUSY));
    assert!(nd.stop(&mut m));
    nd.detach_event().unwrap();
}

#[test]
fn rs_ifindex_mismatch() {
    let mut m = State::new();
    let nd = new_ndisc();
    set_callback_count(&nd);
    nd.start(&mut m).unwrap();
    m.router_fd = Some(take_router_fd());

    TEST_IFINDEX.set(43);
    send_ra(&m, &RA_DNSSL, 0);
    m.run();
    assert_eq!(m.count, 0);
    nd.stop(&mut m);
}

#[test]
fn ignores_own_messages() {
    let mut m = State::new();
    let nd = new_ndisc();
    set_callback_count(&nd);
    assert_eq!(
        nd.set_link_local_address(Some(Ipv6Addr::LOCALHOST)),
        Err(Errno::EINVAL)
    );
    nd.set_link_local_address(Some(DUMMY_LINK_LOCAL)).unwrap();
    nd.start(&mut m).unwrap();
    m.router_fd = Some(take_router_fd());
    for expected in [0, 1] {
        send_ra(&m, &RA_DNSSL, 0);
        m.run();
        assert_eq!(m.count, expected);
        nd.set_link_local_address(None).unwrap();
    }
}

#[test]
fn rs_after_zero_lifetime_ra() {
    let mut m = State::new();
    let nd = new_ndisc();
    set_callback_count(&nd);
    nd.start(&mut m).unwrap();
    m.watch(|m| {
        assert_eq!(m.read().as_deref(), Ok(RS));
        m.exit = true;
    });

    let mut advertisement = [0; 16];
    advertisement[0] = ND_ROUTER_ADVERT;
    m.write(&advertisement);
    m.run();
    assert_eq!(m.count, 1);
    let timer = nd.timeout_event_source.get().unwrap();
    assert_eq!(m.event.enabled(timer), Enabled::OneShot);

    m.event.set_time(timer, 0).unwrap();
    m.run_loop();
}

fn test_rs(dnssl: &'static [u8]) {
    let mut m = State::new();
    let nd = new_ndisc();
    set_callback_ra(&nd, dnssl);

    assert!(!nd.stop(&mut m));
    assert_eq!(nd.start(&mut m), Ok(true));
    assert_eq!(nd.start(&mut m), Ok(false));
    assert!(nd.stop(&mut m));

    assert_eq!(nd.start(&mut m), Ok(true));
    m.watch(move |m| {
        assert_eq!(m.read().as_deref(), Ok(RS));
        send_ra(m, dnssl, 0);
    });
    m.run_loop();
}

#[test]
fn rs() {
    test_rs(&RA_DNSSL);
}

#[test]
fn invalid_domain() {
    test_rs(&RA_INVALID_DNSSL);
}

fn send_na(m: &State, flags: u32) {
    #[rustfmt::skip]
    let mut advertisement = [
        // struct nd_neighbor_advert
        0x88, 0x00, 0xde, 0x83, 0x00, 0x00, 0x00, 0x00,
        0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        // type = 0x02 (SD_NDISC_OPTION_TARGET_LL_ADDRESS), length = 8
        0x01, 0x01, b'A', b'B', b'C', b'1', b'2', b'3',
    ];
    advertisement[4..8].copy_from_slice(&flags.to_be_bytes());
    m.write(&advertisement);
}

#[test]
fn na() {
    let mut m = State::new();
    let nd = new_ndisc();
    nd.set_callback(Some(Rc::new(|m: &mut State, _, event| {
        const FLAGS: [u32; 5] = [
            0,
            0,
            ND_NA_FLAG_ROUTER,
            ND_NA_FLAG_SOLICITED,
            ND_NA_FLAG_SOLICITED | ND_NA_FLAG_OVERRIDE,
        ];
        let NDiscEvent::Neighbor(na) = event else {
            return;
        };
        assert_eq!(na.get_sender_address(), Ok(DUMMY_LINK_LOCAL));
        assert_eq!(
            na.get_target_address(),
            Ok("fe80::fe80:0:0:1".parse().unwrap())
        );
        assert_eq!(na.get_target_mac(), Err(Errno::ENODATA));
        let flags = na.get_flags();
        assert_eq!(na.is_router(), flags & ND_NA_FLAG_ROUTER != 0);
        assert_eq!(na.is_solicited(), flags & ND_NA_FLAG_SOLICITED != 0);
        assert_eq!(na.is_override(), flags & ND_NA_FLAG_OVERRIDE != 0);
        assert_eq!(flags, FLAGS[m.count]);
        m.count += 1;
        match FLAGS.get(m.count) {
            Some(flags) => send_na(m, *flags),
            None => m.exit = true,
        }
    })));
    nd.start(&mut m).unwrap();
    m.watch(|m| {
        m.read().unwrap();
        send_na(m, 0);
    });
    m.run_loop();
}

#[test]
fn na_target_address() {
    let nd = NDisc::<State>::new();
    let parse = |flags: u32, target: &str| {
        let target: Ipv6Addr = target.parse().unwrap();
        let raw = [
            &[ND_NEIGHBOR_ADVERT, 0, 0, 0],
            &flags.to_be_bytes()[..],
            &target.octets(),
        ]
        .concat();
        NDiscNeighbor::parse(&nd, make_packet(&raw)).and_then(|na| na.get_target_address())
    };
    assert_eq!(parse(0, "::"), Ok(DUMMY_LINK_LOCAL));
    assert_eq!(parse(0, "2001:db8::1"), Err(Errno::EBADMSG));
    assert_eq!(
        parse(ND_NA_FLAG_SOLICITED, "2001:db8::1"),
        Ok("2001:db8::1".parse().unwrap())
    );
}

#[test]
fn redirect() {
    let nd = NDisc::<State>::new();
    let parse = |target: &str, destination: &str| {
        let [target, destination] =
            [target, destination].map(|a| a.parse::<Ipv6Addr>().unwrap().octets());
        let header = [ND_REDIRECT, 0, 0, 0, 0, 0, 0, 0];
        let options = [&b"\x02\x01ABC123\x04\x06\0\0\0\0\0\0"[..], &[0x60; 40]].concat();
        NDiscRedirect::parse(
            &nd,
            make_packet(&[&header, &target[..], &destination, &options].concat()),
        )
    };
    let rd = parse("fe80::1", "2001:db8::1").unwrap();
    assert_eq!(
        rd.get_target_address(),
        "fe80::1".parse::<Ipv6Addr>().unwrap()
    );
    assert_eq!(
        rd.get_destination_address(),
        "2001:db8::1".parse::<Ipv6Addr>().unwrap()
    );
    assert_eq!(rd.get_target_mac(), Ok(MAC_ADDR));
    assert_eq!(rd.get_redirected_header(), Ok([0x60; 40]));
    rd.set_sender_address(Some("fe80::2".parse().unwrap()));
    assert_eq!(rd.get_sender_address(), Ok("fe80::2".parse().unwrap()));

    assert!(parse("2001:db8::1", "2001:db8::1").is_ok());
    for (target, destination) in [
        ("2001:db8::2", "2001:db8::1"),
        ("fe80::1", "::"),
        ("fe80::1", "ff02::1"),
    ] {
        assert_eq!(
            parse(target, destination).err(),
            Some(Errno::EBADMSG),
            "{target} {destination}"
        );
    }
}

#[test]
fn router_flags_to_string() {
    assert_eq!(ndisc_router_flags_to_string(0x0066_5544_3322_1108), None);
    assert_eq!(ndisc_router_flags_to_string(0x40).as_deref(), Some("other"));
    assert_eq!(
        ndisc_router_flags_to_string(0xe0).as_deref(),
        Some("managed, other, home-agent")
    );
}

#[test]
fn timeout() {
    const COUNT: usize = 20;
    let mut m = State::new();
    let nd = new_ndisc();
    nd.start(&mut m).unwrap();

    let last = std::cell::Cell::new(0);
    let nd_ = nd.clone();
    m.watch(move |m| {
        m.read().unwrap();
        m.count += 1;
        m.exit = m.count >= COUNT;

        let around = |val: Usec, random: Usec| val - random / 10..=val + random / 10;
        let expected = if last.get() == 0 {
            // initial RT = IRT + RAND*IRT
            around(
                NDISC_ROUTER_SOLICITATION_INTERVAL,
                NDISC_ROUTER_SOLICITATION_INTERVAL,
            )
        } else if last.get() * 2 > NDISC_MAX_ROUTER_SOLICITATION_INTERVAL {
            around(
                NDISC_MAX_ROUTER_SOLICITATION_INTERVAL,
                NDISC_MAX_ROUTER_SOLICITATION_INTERVAL,
            )
        } else {
            // next RT = 2*RTprev + RAND*RTprev
            around(2 * last.get(), last.get())
        };
        let t = nd_.retransmit_time.get();
        assert!(expected.contains(&t), "{t} is not in {expected:?}");
        last.set(t);
        m.event
            .set_time(nd_.timeout_event_source.get().unwrap(), 0)
            .unwrap();
    });
    m.run_loop();
}

/// The first part of upstream's fuzz-ndisc-rs.c.
#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_ndisc_rs() {
    sd_basic::log::fuzz_setup_logging();
    Target::new("fuzz-ndisc-rs").run(|data| {
        let mut m = State::new();
        let nd = new_ndisc();
        nd.set_callback(Some(Rc::new(|_, _, event| {
            if let NDiscEvent::Router(rt) = event {
                let mut more = rt.option_rewind();
                while more {
                    rt.option_get_raw().unwrap();
                    more = rt.option_next();
                }
            }
        })));
        nd.start(&mut m).unwrap();
        m.router_fd = Some(take_router_fd());
        m.write(data);
        sd_event::run(&mut m, 0).unwrap();
        assert!(nd.stop(&mut m));
    });
}
