//! Options that are sent and parsed again have to be the same. After upstream's test-ndisc-option.c.

use fuzz_harness::Target;
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::AsFd;

use sd_basic::Errno;
use sd_basic::time::{TripleTimestamp, USEC_INFINITY, USEC_PER_HOUR, USEC_PER_SEC, Usec, now};

use super::icmp6_test_util::{enable, pair};
use crate::icmp6_packet::Icmp6Packet;
use crate::icmp6_util::IN6_ADDR_ALL_ROUTERS_MULTICAST;
use crate::ndisc_option::*;
use crate::sd_dns_resolver::{DnsAlpnFlags, DnsResolver};
use crate::sd_ndisc_protocol::*;

const RA: [u8; 16] = [
    ND_ROUTER_ADVERT,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
];

fn ndisc_round_trip(options: &NDiscOptions) {
    enable();
    let (ours, theirs) = pair(libc::SOCK_DGRAM);
    ndisc_send(
        theirs.as_fd(),
        Ipv6Addr::UNSPECIFIED,
        &RA,
        options,
        now(libc::CLOCK_BOOTTIME),
    )
    .unwrap();
    let packet = Icmp6Packet::receive(ours.as_fd()).unwrap();
    let reparsed = NDiscOptions::parse(&packet).unwrap();
    assert_eq!(options.len(), reparsed.len());
    for option in options.iter() {
        assert!(
            reparsed.iter().any(|p| p == option),
            "{option:?} is not in {reparsed:?}"
        );
    }
}

/// Parses a Router Advertisement with one option after the header.
fn parse_one(option: &[u8]) -> Option<NDiscOption> {
    let packet = Icmp6Packet::new(
        0,
        Ipv6Addr::UNSPECIFIED,
        TripleTimestamp::NULL,
        [RA.as_slice(), option].concat(),
    );
    let options = NDiscOptions::parse(&packet).unwrap();
    options.iter().next().cloned()
}

fn addr(s: &str) -> Ipv6Addr {
    s.parse().unwrap()
}

fn strings(l: &[&str]) -> Vec<String> {
    l.iter().map(ToString::to_string).collect()
}

#[test]
fn ndisc_mac() {
    let mut options = NDiscOptions::default();
    options
        .set_link_layer_address(SD_NDISC_OPTION_SOURCE_LL_ADDRESS, Some(*b"ABC123"))
        .unwrap();
    options
        .set_link_layer_address(SD_NDISC_OPTION_TARGET_LL_ADDRESS, Some(*b"ABC124"))
        .unwrap();
    ndisc_round_trip(&options);
}

fn append_prefix(
    options: &mut NDiscOptions,
    flags: u8,
    prefixlen: u8,
    address: &str,
    valid: Usec,
    preferred: Usec,
) {
    options
        .set_prefix(NDiscPrefix {
            flags,
            prefixlen,
            address: addr(address),
            valid_lifetime: valid,
            preferred_lifetime: preferred,
            valid_until: USEC_INFINITY,
            preferred_until: USEC_INFINITY,
        })
        .unwrap();
}

#[test]
fn ndisc_prefix() {
    let mut options = NDiscOptions::default();
    append_prefix(
        &mut options,
        0,
        72,
        "dead:beef:0:1::",
        2 * USEC_PER_HOUR,
        USEC_PER_HOUR,
    );
    append_prefix(
        &mut options,
        ND_OPT_PI_FLAG_AUTO,
        64,
        "dead:beef:0:2::",
        3 * USEC_PER_HOUR,
        USEC_PER_HOUR,
    );
    append_prefix(
        &mut options,
        ND_OPT_PI_FLAG_ONLINK,
        64,
        "dead:beef:0:3::",
        4 * USEC_PER_HOUR,
        USEC_PER_HOUR,
    );
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_mtu() {
    let mut options = NDiscOptions::default();
    options.set_mtu(4096).unwrap();
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_home_agent() {
    let mut options = NDiscOptions::default();
    options
        .set_home_agent(NDiscHomeAgent {
            preference: 128,
            lifetime: USEC_PER_HOUR,
            valid_until: USEC_INFINITY,
        })
        .unwrap();
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_route() {
    let mut options = NDiscOptions::default();
    for (preference, prefixlen, address, hours) in [
        (SD_NDISC_PREFERENCE_LOW, 64, "dead:beef:0:1::", 1),
        (SD_NDISC_PREFERENCE_MEDIUM, 72, "dead:beef:0:2::", 2),
        (SD_NDISC_PREFERENCE_HIGH, 80, "dead:beef:0:3::", 3),
    ] {
        options
            .set_route(NDiscRoute {
                preference,
                prefixlen,
                address: addr(address),
                lifetime: hours * USEC_PER_HOUR,
                valid_until: USEC_INFINITY,
            })
            .unwrap();
    }
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_rdnss() {
    let mut options = NDiscOptions::default();
    for (addresses, hours) in [
        (&["dead:beef::1"][..], 1),
        (&["dead:beef::2", "dead:beef::3", "dead:beef::4"], 2),
    ] {
        let addresses = addresses.iter().map(|a| addr(a)).collect();
        options
            .set_rdnss(NDiscRdnss {
                addresses,
                lifetime: hours * USEC_PER_HOUR,
                valid_until: USEC_INFINITY,
            })
            .unwrap();
    }
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_flags_extension() {
    let mut options = NDiscOptions::default();
    options
        .add_flags_extension(0, 0x0066_5544_3322_1100)
        .unwrap();
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_dnssl() {
    let mut options = NDiscOptions::default();
    for (domains, hours) in [
        (&["dns1.example.com"][..], 1),
        (
            &["dns2.example.com", "dns3.example.com", "dns4.example.com"],
            2,
        ),
    ] {
        let domains = strings(domains);
        options
            .set_dnssl(NDiscDnssl {
                domains,
                lifetime: hours * USEC_PER_HOUR,
                valid_until: USEC_INFINITY,
            })
            .unwrap();
    }
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_captive_portal() {
    let mut options = NDiscOptions::default();
    options
        .set_captive_portal("https://captive-portal.example.com")
        .unwrap();
    ndisc_round_trip(&options);
}

#[test]
fn ndisc_prefix64() {
    let mut options = NDiscOptions::default();
    for (prefixlen, prefix, hours) in [
        (56, "dead:beef:0:1::", 1),
        (64, "dead:beef:0:2::", 2),
        (96, "dead:beef:0:3::", 3),
    ] {
        options
            .set_prefix64(NDiscPrefix64 {
                prefixlen,
                prefix: addr(prefix),
                lifetime: hours * USEC_PER_HOUR,
                valid_until: USEC_INFINITY,
            })
            .unwrap();
    }
    ndisc_round_trip(&options);
}

fn append_dnr(
    options: &mut NDiscOptions,
    priority: u16,
    auth_name: &str,
    addrs: &[&str],
    transports: DnsAlpnFlags,
    port: u16,
    dohpath: Option<&str>,
) {
    let resolver = DnsResolver {
        priority,
        auth_name: Some(auth_name.into()),
        family: libc::AF_INET6,
        addrs: addrs.iter().map(|a| IpAddr::V6(addr(a))).collect(),
        transports,
        port,
        dohpath: dohpath.map(Into::into),
    };
    options
        .set_encrypted_dns(NDiscDnr {
            resolver,
            lifetime: 3600 * USEC_PER_SEC,
            valid_until: USEC_INFINITY,
        })
        .unwrap();
}

#[test]
fn ndisc_dnr() {
    let mut options = NDiscOptions::default();
    append_dnr(
        &mut options,
        1,
        "dns.example.com",
        &["2001:db8::1"],
        DnsAlpnFlags::DOT,
        0,
        None,
    );
    append_dnr(
        &mut options,
        5,
        "resolver.example.org",
        &["2001:db8::53", "2001:db8::54", "2001:db8::55"],
        DnsAlpnFlags::DOT | DnsAlpnFlags::HTTP_2_TLS | DnsAlpnFlags::HTTP_3 | DnsAlpnFlags::DOQ,
        853,
        Some("/dns-query{?dns}"),
    );
    ndisc_round_trip(&options);
}

#[test]
fn redirected_header() {
    let mut options = NDiscOptions::default();
    options
        .add_redirected_header(0, Some(std::array::from_fn(|i| i as u8)))
        .unwrap();
    ndisc_round_trip(&options);
    options.add_redirected_header(0, None).unwrap();
    assert!(options.is_empty());
}

#[test]
fn replaces_or_refuses_conflicting_options() {
    let mut options = NDiscOptions::default();
    let prefix = |valid_lifetime| NDiscPrefix {
        flags: 0,
        prefixlen: 64,
        // What is not part of the network does not matter.
        address: addr(if valid_lifetime == 1 {
            "2001:db8::1"
        } else {
            "2001:db8::2"
        }),
        valid_lifetime,
        preferred_lifetime: 0,
        valid_until: USEC_INFINITY,
        preferred_until: USEC_INFINITY,
    };
    options.set_prefix(prefix(1)).unwrap();
    options.set_prefix(prefix(2)).unwrap();
    assert_eq!(options.add_prefix(16, prefix(3)), Err(Errno::EEXIST));
    options.set_mtu(1280).unwrap();
    options.set_mtu(1281).unwrap();
    assert_eq!(options.add_mtu(16, 1282), Err(Errno::EEXIST));
    assert_eq!(options.len(), 2);
    assert!(
        options
            .iter()
            .any(|o| matches!(o, NDiscOption::Prefix(p) if p.valid_lifetime == 2))
    );
    assert_eq!(
        options.get_by_type(SD_NDISC_OPTION_MTU),
        Some(&NDiscOption::Mtu(1281))
    );

    options.remove_prefix(addr("2001:db8::"), 63);
    assert_eq!(options.len(), 2);
    options.remove_prefix(addr("2001:db8::"), 64);
    options.remove_by_type(SD_NDISC_OPTION_MTU);
    assert!(options.is_empty());
}

#[test]
fn limits_the_number_of_options() {
    let mut options = NDiscOptions::default();
    let rdnss = NDiscRdnss {
        addresses: vec![addr("::1")],
        lifetime: 0,
        valid_until: USEC_INFINITY,
    };
    for _ in 0..128 {
        options.set_rdnss(rdnss.clone()).unwrap();
    }
    assert_eq!(options.set_rdnss(rdnss), Err(Errno::ETOOMANYREFS));
}

#[test]
fn lifetimes_are_adjusted() {
    enable();
    let sent = |options: &NDiscOptions, timestamp| {
        let (ours, theirs) = pair(libc::SOCK_DGRAM);
        ndisc_send(
            theirs.as_fd(),
            Ipv6Addr::UNSPECIFIED,
            &RA,
            options,
            timestamp,
        )
        .unwrap();
        NDiscOptions::parse(&Icmp6Packet::receive(ours.as_fd()).unwrap()).unwrap()
    };
    let mut options = NDiscOptions::default();
    options
        .set_prefix(NDiscPrefix {
            flags: 0,
            prefixlen: 64,
            address: addr("2001:db8::"),
            valid_lifetime: 100 * USEC_PER_SEC,
            preferred_lifetime: 50 * USEC_PER_SEC,
            valid_until: 1000 * USEC_PER_SEC,
            preferred_until: 900 * USEC_PER_SEC,
        })
        .unwrap();
    for (timestamp, valid, preferred) in [(0, 100, 50), (870, 100, 30), (950, 50, 0), (2000, 0, 0)]
    {
        let options = sent(&options, timestamp * USEC_PER_SEC);
        let Some(NDiscOption::Prefix(p)) = options.iter().next() else {
            panic!("no prefix")
        };
        assert_eq!(
            (p.valid_lifetime, p.preferred_lifetime),
            (valid * USEC_PER_SEC, preferred * USEC_PER_SEC),
            "{timestamp}"
        );
    }
}

#[test]
fn captive_portal_padding() {
    let portal = |s: &str| Some(NDiscOption::CaptivePortal(s.into()));
    assert_eq!(parse_one(b"\x25\x01http:a"), portal("http:a"));
    assert_eq!(parse_one(b"\x25\x01http:\0"), portal("http:"));
    assert_eq!(
        parse_one(b"\x25\x02http:a\0\0\0\0\0\0\0\0"),
        portal("http:a")
    );
    // Nothing, something after the end, too much padding, and a character that is not allowed.
    for invalid in [
        &b"\x25\x01\0\0\0\0\0\0"[..],
        b"\x25\x01\0ttp:a",
        b"\x25\x02http:\0\0\0\0\0\0\0\0\0",
        b"\x25\x01http \0",
        b"\x25\x01http\xff\0",
    ] {
        assert_eq!(parse_one(invalid), None, "{invalid:?}");
    }
}

#[test]
fn dnssl_labels() {
    let domains = |option: &[u8]| match parse_one(option) {
        Some(NDiscOption::Dnssl(d)) => d.domains,
        o => panic!("{o:?}"),
    };
    assert_eq!(
        domains(b"\x1f\x02\0\0\0\0\0\x01\x01a\x02b.\0\0\0"),
        ["a.b\\."]
    );
    assert_eq!(
        domains(b"\x1f\x03\0\0\0\0\0\x01\x09localhost\0\x01a\0\0\0"),
        ["a"]
    );
    for invalid in [
        &b"\x1f\x01\0\0\0\0\0\0"[..],
        b"\x1f\x02\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        // Only the local host, a compressed name, and names that do not end.
        b"\x1f\x03\0\0\0\0\0\x01\x09localhost\0\0\0\0\0\0",
        b"\x1f\x02\0\0\0\0\0\x01\xc0\x08\0\0\0\0\0\0",
        b"\x1f\x02\0\0\0\0\0\x01\x07abcdefg",
        b"\x1f\x02\0\0\0\0\0\x01\x08abcdefg",
    ] {
        assert_eq!(parse_one(invalid), None, "{invalid:?}");
    }
}

#[test]
fn option_header() {
    let parse = |data: &[u8], offset| {
        let packet = Icmp6Packet::new(
            0,
            Ipv6Addr::UNSPECIFIED,
            TripleTimestamp::NULL,
            data.to_vec(),
        );
        ndisc_option_parse(&packet, offset).map(<[u8]>::to_vec)
    };
    let option = b"\x05\x01\0\0\0\0\x05\0";
    assert_eq!(parse(option, 0).as_deref(), Ok(&option[..]));
    assert_eq!(parse(option, 8), Err(Errno::ESPIPE));
    for (data, offset) in [
        (&option[..], 9),
        (option, 7),
        (&option[..7], 0),
        (b"\x05\0\0\0\0\0\0\0", 0),
    ] {
        assert_eq!(parse(data, offset), Err(Errno::EBADMSG), "{offset}");
    }
}

/// The third part of upstream's fuzz-ndisc-rs.c: whatever is accepted can be sent and parsed again.
#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_ndisc_rs_options() {
    sd_basic::log::fuzz_setup_logging();
    enable();
    Target::new("fuzz-ndisc-rs").run(|data| {
        let packet = Icmp6Packet::new(
            0,
            Ipv6Addr::UNSPECIFIED,
            TripleTimestamp::NULL,
            data.to_vec(),
        );
        let Ok(options) = NDiscOptions::parse(&packet) else {
            return;
        };
        let (ours, theirs) = pair(libc::SOCK_DGRAM);
        ndisc_send(
            theirs.as_fd(),
            IN6_ADDR_ALL_ROUTERS_MULTICAST,
            &packet.raw_packet,
            &options,
            0,
        )
        .unwrap();
        if let Ok(packet) = Icmp6Packet::receive(ours.as_fd()) {
            NDiscOptions::parse(&packet).unwrap();
        }
    });
}
