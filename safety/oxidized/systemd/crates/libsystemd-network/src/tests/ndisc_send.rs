//! Upstream's test-ndisc-send.c is a program that sends one message of each type. These are the same messages.

use std::net::Ipv6Addr;
use std::os::fd::AsFd;

use sd_basic::Errno;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC};

use super::icmp6_test_util::{enable, pair};
use crate::ndisc_option::{NDiscOptions, NDiscRoute, ndisc_send};
use crate::sd_ndisc_protocol::*;

const TARGET: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);

fn send_icmp6(hdr: &[u8], options: &NDiscOptions) -> Result<Vec<u8>, Errno> {
    enable();
    let (ours, theirs) = pair(libc::SOCK_DGRAM);
    ndisc_send(theirs.as_fd(), Ipv6Addr::UNSPECIFIED, hdr, options, 0)?;
    let mut buf = vec![0; 2048];
    let n = nix::unistd::read(ours, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

#[test]
fn header_of_each_type() {
    let mut options = NDiscOptions::default();
    options
        .add_link_layer_address(SD_NDISC_OPTION_SOURCE_LL_ADDRESS, 0, Some(*b"ABC123"))
        .unwrap();
    let target = TARGET.octets();
    for hdr in [
        vec![ND_ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0],
        vec![
            ND_ROUTER_ADVERT,
            0,
            0,
            0,
            64,
            ND_RA_FLAG_MANAGED,
            0,
            30,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            2,
        ],
        [&[ND_NEIGHBOR_SOLICIT, 0, 0, 0, 0, 0, 0, 0], &target[..]].concat(),
        [&[ND_NEIGHBOR_ADVERT, 0, 0, 0, 0xe0, 0, 0, 0], &target[..]].concat(),
        [&[ND_REDIRECT, 0, 0, 0, 0, 0, 0, 0], &target[..], &target].concat(),
    ] {
        let expected = [&hdr[..], b"\x01\x01ABC123"].concat();
        assert_eq!(send_icmp6(&hdr, &options), Ok(expected));
        // What is behind the header is not sent.
        assert_eq!(
            send_icmp6(&[&hdr[..], &[1, 2, 3]].concat(), &NDiscOptions::default()),
            Ok(hdr.clone())
        );
        assert_eq!(send_icmp6(&hdr[1..], &options), Err(Errno::EINVAL));
    }
}

#[test]
fn options_are_sorted_by_type() {
    let mut options = NDiscOptions::default();
    options
        .add_route(
            0,
            NDiscRoute {
                preference: SD_NDISC_PREFERENCE_LOW,
                prefixlen: 0,
                address: Ipv6Addr::UNSPECIFIED,
                lifetime: 60 * USEC_PER_SEC,
                valid_until: USEC_INFINITY,
            },
        )
        .unwrap();
    options.add_mtu(0, 1500).unwrap();
    options.add_redirected_header(0, Some([6; 40])).unwrap();
    options
        .add_link_layer_address(SD_NDISC_OPTION_TARGET_LL_ADDRESS, 0, Some(*b"ABC124"))
        .unwrap();
    options
        .add_link_layer_address(SD_NDISC_OPTION_SOURCE_LL_ADDRESS, 0, Some(*b"ABC123"))
        .unwrap();

    let hdr = [ND_ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0];
    let expected = [
        &hdr[..],
        b"\x01\x01ABC123",
        b"\x02\x01ABC124",
        &[4, 6, 0, 0, 0, 0, 0, 0],
        &[6; 40],
        &[5, 1, 0, 0, 0, 0, 5, 0xdc],
        &[24, 1, 0, 0x18, 0, 0, 0, 60],
    ]
    .concat();
    assert_eq!(send_icmp6(&hdr, &options), Ok(expected));
}
