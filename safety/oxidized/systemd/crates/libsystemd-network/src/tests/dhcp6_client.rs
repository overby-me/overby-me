use fuzz_harness::Target;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::Write;
use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::socket_util::socketpair;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC};
use sd_event::{EventLoop, HasEventLoop};

use crate::dhcp6_network::hook::{HOOK, Hook};
use crate::dhcp6_option::*;
use crate::dhcp6_protocol::*;
use crate::sd_dhcp6_client::{Dhcp6Client, Dhcp6ClientEvent};
use crate::sd_dhcp6_lease::Dhcp6Lease;
use crate::sd_dhcp6_protocol::*;

struct Test {
    event: EventLoop<Test>,
    exit: bool,
}

impl HasEventLoop for Test {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl Test {
    fn new() -> Self {
        Self {
            event: EventLoop::new().unwrap(),
            exit: false,
        }
    }
}

const LOCAL_ADDRESS: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
const IA_ID: u32 = 0x0ecfa37d;

fn addr(s: &str) -> Ipv6Addr {
    s.parse().unwrap()
}

#[test]
fn client_basic() {
    let client = Dhcp6Client::<Test>::new();

    assert_eq!(client.set_ifindex(15), Ok(()));
    assert_eq!(client.set_ifindex(42), Ok(()));
    assert_eq!(client.set_ifindex(0), Err(Errno::EINVAL));

    assert_eq!(client.set_mac(b"ABC123", libc::ARPHRD_ETHER), Ok(()));
    assert_eq!(
        client.set_mac(b"ABC12", libc::ARPHRD_ETHER),
        Err(Errno::EINVAL)
    );

    assert_eq!(client.set_fqdn(Some("host")), Ok(()));
    assert_eq!(client.set_fqdn(Some("host.domain")), Ok(()));
    assert_eq!(client.set_fqdn(None), Ok(()));
    assert_eq!(client.set_fqdn(Some("~host")), Err(Errno::EINVAL));
    assert_eq!(client.set_fqdn(Some("~host.domain")), Err(Errno::EINVAL));

    assert_eq!(
        client.set_request_option(SD_DHCP6_OPTION_CLIENTID),
        Err(Errno::EINVAL)
    );
    assert_eq!(client.set_request_option(10), Err(Errno::EINVAL));
    for option in [
        SD_DHCP6_OPTION_DNS_SERVER,
        SD_DHCP6_OPTION_NTP_SERVER,
        SD_DHCP6_OPTION_SNTP_SERVER,
        SD_DHCP6_OPTION_SIP_SERVER_ADDRESS,
        SD_DHCP6_OPTION_SIP_SERVER_DOMAIN_NAME,
        SD_DHCP6_OPTION_VENDOR_OPTS,
        SD_DHCP6_OPTION_DOMAIN,
        SD_DHCP6_OPTION_NIS_SERVER,
        SD_DHCP6_OPTION_NISP_SERVER,
    ] {
        assert_eq!(client.set_request_option(option), Ok(()));
        assert_eq!(client.set_request_option(option), Err(Errno::EEXIST));
    }

    client.set_information_request(true).unwrap();
    assert!(client.get_information_request());
    client.set_information_request(false).unwrap();
    assert!(!client.get_information_request());

    assert!(client.get_address_request());
    client.set_address_request(true).unwrap();
    assert!(client.get_address_request());
    client.set_prefix_delegation(false).unwrap();
    assert!(client.get_address_request() && !client.get_prefix_delegation());
    client.set_prefix_delegation(true).unwrap();
    assert!(client.get_address_request() && client.get_prefix_delegation());

    client.set_callback(None);
    assert_eq!(client.detach_event(), Ok(()));
}

#[test]
fn parse_domain() {
    assert_eq!(
        dhcp6_option_parse_domainname(b"\x07example\x03com\0").as_deref(),
        Ok("example.com")
    );
    assert_eq!(
        dhcp6_option_parse_domainname(b"\x04test").as_deref(),
        Ok("test")
    );
    assert!(dhcp6_option_parse_domainname(b"\0").is_err());

    let list = dhcp6_option_parse_domainname_list(b"\x07example\x03com\0\x06foobar\0").unwrap();
    assert_eq!(list, ["example.com", "foobar"]);
    assert!(dhcp6_option_parse_domainname_list(&[1, b'a', 0, 20, b'b', b'c']).is_err());
    assert!(dhcp6_option_parse_domainname_list(b"\0\0").is_err());
}

#[test]
fn option() {
    const ORO: u8 = SD_DHCP6_OPTION_ORO as u8;
    const VENDOR_CLASS: u8 = SD_DHCP6_OPTION_VENDOR_CLASS as u8;
    let packet = [
        b"FOOHOGE\0",
        &[ORO][..],
        b"\0\x07ABCDEFG\0",
        &[VENDOR_CLASS],
        b"\0\x09123456789BAR",
    ]
    .concat();

    assert_eq!(dhcp6_option_parse(&[], &mut 0), Err(Errno::EBADMSG));
    assert_eq!(dhcp6_option_parse(&[], &mut 3), Err(Errno::EBADMSG));

    let mut offset = 7;
    let mut buf = packet[..7].to_vec();
    let (code, data) = dhcp6_option_parse(&packet, &mut offset).unwrap();
    assert_eq!((code, data), (SD_DHCP6_OPTION_ORO, &b"ABCDEFG"[..]));
    dhcp6_option_append(&mut buf, code, data).unwrap();
    let (code, data) = dhcp6_option_parse(&packet, &mut offset).unwrap();
    assert_eq!(
        (code, data),
        (SD_DHCP6_OPTION_VENDOR_CLASS, &b"123456789"[..])
    );
    dhcp6_option_append(&mut buf, code, data).unwrap();
    assert_eq!(buf, packet[..packet.len() - 3]);
}

#[rustfmt::skip]
const OPTION1: &[u8] = &[
    /* IA NA */
    0x00, 0x03, 0x00, 0x12, 0x1a, 0x1d, 0x1a, 0x1d,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02,
    /* status option */
    0x00, 0x0d, 0x00, 0x02, 0x00, 0x01,
];
#[rustfmt::skip]
const OPTION2: &[u8] = &[
    /* IA NA */
    0x00, 0x03, 0x00, 0x2e, 0x1a, 0x1d, 0x1a, 0x1d,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02,
    /* IA Addr */
    0x00, 0x05, 0x00, 0x1e,
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
    0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
    0x01, 0x02, 0x03, 0x04, 0x0a, 0x0b, 0x0c, 0x0d,
    /* IA address status option */
    0x00, 0x0d, 0x00, 0x02, 0x00, 0x01,
];
#[rustfmt::skip]
const OPTION3: &[u8] = &[
    /* IA NA */
    0x00, 0x03, 0x00, 0x34, 0x1a, 0x1d, 0x1a, 0x1d,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02,
    /* IA Addr */
    0x00, 0x05, 0x00, 0x24,
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
    0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
    0x01, 0x02, 0x03, 0x04, 0x0a, 0x0b, 0x0c, 0x0d,
    /* IA address status option */
    0x00, 0x0d, 0x00, 0x08, 0x00, 0x00, b'f',  b'o',
    b'o',  b'b',  b'a',  b'r',
];
#[rustfmt::skip]
const OPTION4: &[u8] = &[
    /* IA PD */
    0x00, 0x19, 0x00, 0x2f, 0x1a, 0x1d, 0x1a, 0x1d,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02,
    /* IA PD Prefix */
    0x00, 0x1a, 0x00, 0x1f,
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
    0x80, 0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe,
    0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00,
    /* PD prefix status option */
    0x00, 0x0d, 0x00, 0x02, 0x00, 0x00,
];
#[rustfmt::skip]
const OPTION5: &[u8] = &[
    /* IA PD */
    0x00, 0x19, 0x00, 0x52, 0x1a, 0x1d, 0x1a, 0x1d,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02,
    /* IA PD Prefix #1 */
    0x00, 0x1a, 0x00, 0x1f,
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
    0x80, 0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe,
    0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00,
    /* PD prefix status option */
    0x00, 0x0d, 0x00, 0x02, 0x00, 0x00,
    /* IA PD Prefix #2 */
    0x00, 0x1a, 0x00, 0x1f,
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
    0x80, 0x20, 0x01, 0x0d, 0xb8, 0xc0, 0x00, 0xd0,
    0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00,
    /* PD prefix status option */
    0x00, 0x0d, 0x00, 0x02, 0x00, 0x00,
];
#[rustfmt::skip]
const OPTION6: &[u8] = &[
    /* IA PD */
    0x00, 0x19, 0x00, 0x29, 0x1a, 0x1d, 0x1a, 0x1d,
    0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02,
    /* IA PD Prefix, with an invalid prefix length of 0 */
    0x00, 0x1a, 0x00, 0x19,
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
    0x00, 0x20, 0x01, 0x0d, 0xb8, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00,
];
#[test]
fn option_status() {
    let client = Dhcp6Client::<Test>::new();
    let parse = |iaid, option: &[u8], len: usize| {
        let code = u16::from_be_bytes([option[0], option[1]]);
        dhcp6_option_parse_ia(&client, iaid, code, &option[4..4 + len])
    };
    let parse_all = |option: &[u8]| {
        let len = usize::from(u16::from_be_bytes([option[2], option[3]]));
        assert_eq!(option.len(), 4 + len);
        parse(0x1a1d1a1d, option, len)
    };

    assert_eq!(parse(0, OPTION1, 0x12), Err(Errno::ENOANO));
    assert_eq!(parse_all(OPTION1), Err(Errno::EINVAL));
    assert_eq!(parse(0x1a1d1a1d, OPTION1, 17), Err(Errno::EBADMSG));
    assert_eq!(parse(0x1a1d1a1d, OPTION1, 4), Err(Errno::EBADMSG));
    assert_eq!(parse_all(OPTION2), Err(Errno::ENODATA));
    assert_eq!(parse_all(OPTION3).unwrap().addresses.len(), 1);

    let ia = parse_all(OPTION4).unwrap();
    assert_eq!(
        (ia.id, ia.lifetime_t1, ia.lifetime_t2),
        (0x1a1d1a1d, 0x10001 * USEC_PER_SEC, 0x20002 * USEC_PER_SEC)
    );
    assert_eq!(
        ia.addresses,
        [Dhcp6Address {
            address: addr("2001:db8:dead:beef::"),
            prefixlen: 128,
            lifetime_preferred: 0x01020304 * USEC_PER_SEC,
            lifetime_valid: 0x05060708 * USEC_PER_SEC,
        }]
    );
    let ia = parse_all(OPTION5).unwrap();
    let addresses: Vec<_> = ia.addresses.iter().map(|a| a.address).collect();
    assert_eq!(
        addresses,
        [addr("2001:db8:c000:d00d::"), addr("2001:db8:dead:beef::")]
    );

    // The only prefix has the length 0, which is invalid.
    assert_eq!(parse_all(OPTION6), Err(Errno::ENODATA));
}

#[rustfmt::skip]
const MSG_ISSUE_22099: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_REPLY,
    /* Transaction ID */
    0x7c, 0x4c, 0x16,
    /* Rapid commit */
    0x00, SD_DHCP6_OPTION_RAPID_COMMIT as u8, 0x00, 0x00,
    /* NTP servers */
    0x00, SD_DHCP6_OPTION_NTP_SERVER as u8, 0x00, 0x14,
    /* NTP server (broken sub option and sub option length) */
    0x01, 0x00, 0x10, 0x00,
    0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xde, 0x15, 0xc8, 0xff, 0xfe, 0xef, 0x1e, 0x4e,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, /* DUID-EN */
    0x00, 0x00, 0xab, 0x11, /* pen */
    0x5c, 0x6b, 0x90, 0xec, 0xda, 0x95, 0x15, 0x45, /* id */
    /* Server ID */
    0x00, SD_DHCP6_OPTION_SERVERID as u8, 0x00, 0x0a,
    0x00, 0x03, /* DUID-LL */
    0x00, 0x01, /* htype */
    0xdc, 0x15, 0xc8, 0xef, 0x1e, 0x4e, /* haddr */
    /* preference */
    0x00, SD_DHCP6_OPTION_PREFERENCE as u8, 0x00, 0x01,
    0x00,
    /* DNS servers */
    0x00, SD_DHCP6_OPTION_DNS_SERVER as u8, 0x00, 0x10,
    0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xde, 0x15, 0xc8, 0xff, 0xfe, 0xef, 0x1e, 0x4e,
    /* v6 pcp server */
    0x00, SD_DHCP6_OPTION_V6_PCP_SERVER as u8, 0x00, 0x10,
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0x00, 0xde, 0x15, 0xc8, 0xff, 0xfe, 0xef, 0x1e, 0x4e,
    /* IA_NA */
    0x00, SD_DHCP6_OPTION_IA_NA as u8, 0x00, 0x28,
    0xcc, 0x59, 0x11, 0x7b, /* iaid */
    0x00, 0x00, 0x07, 0x08, /* lifetime T1 */
    0x00, 0x00, 0x0b, 0x40, /* lifetime T2 */
    /* IA_NA (iaaddr suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0x00, 0x6a, 0x05, 0xca, 0xff, 0xfe, 0xf1, 0x51, 0x53, /* address */
    0x00, 0x00, 0x0e, 0x10, /* preferred lifetime */
    0x00, 0x00, 0x1c, 0x20, /* valid lifetime */
    /* IA_PD */
    0x00, SD_DHCP6_OPTION_IA_PD as u8, 0x00, 0x29,
    0xcc, 0x59, 0x11, 0x7b, /* iaid */
    0x00, 0x00, 0x07, 0x08, /* lifetime T1 */
    0x00, 0x00, 0x0b, 0x40, /* lifetime T2 */
    /* IA_PD (iaprefix suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x0e, 0x10, /* preferred lifetime */
    0x00, 0x00, 0x1c, 0x20, /* valid lifetime */
    0x3a, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, /* prefix */
];
#[test]
fn client_parse_message_issue_22099() {
    let client = Dhcp6Client::<Test>::new();
    client.set_iaid(0xcc59117b).unwrap();
    client
        .set_duid_raw(
            2,
            &[
                0x00, 0x00, 0xab, 0x11, 0x5c, 0x6b, 0x90, 0xec, 0xda, 0x95, 0x15, 0x45,
            ],
        )
        .unwrap();
    let lease = Dhcp6Lease::new_from_message(&client, MSG_ISSUE_22099, None, None).unwrap();
    assert!(lease.has_address() && lease.has_pd_prefix());
}

#[rustfmt::skip]
const MSG_ISSUE_24002: &[u8] = &[
    /* Message Type */
    0x07,
    /* Transaction ID */
    0x0e, 0xa5, 0x7c,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, /* DUID-EN */
    0x00, 0x00, 0xab, 0x11, /* pen */
    0x5c, 0x6b, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, /* id */
    /* Server ID */
    0x00, 0x02, 0x00, 0x1a,
    0x00, 0x02, 0x00, 0x00, 0x05, 0x83, 0x30, 0x63, 0x3a, 0x38, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55,
    0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
    /* IA_PD */
    0x00, 0x19, 0x00, 0x29,
    0xaa, 0xbb, 0xcc, 0xdd, /* iaid */
    0x00, 0x00, 0x03, 0x84, /* lifetime (T1) */
    0x00, 0x00, 0x05, 0xa0, /* lifetime (T2) */
    /* IA_PD (iaprefix suboption) */
    0x00, 0x1a, 0x00, 0x19,
    0x00, 0x00, 0x07, 0x08, /* preferred lifetime */
    0x00, 0x00, 0x38, 0x40, /* valid lifetime */
    0x38, /* prefixlen */
    0x20, 0x03, 0x00, 0xff, 0xaa, 0xbb, 0xcc, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, /* prefix */
    /* Rapid commit */
    0x00, 0x0e, 0x00, 0x00,
    /* Trailing invalid byte at the end. See issue #28183. */
    0x00,
];
#[test]
fn client_parse_message_issue_24002() {
    let client = Dhcp6Client::<Test>::new();
    client.set_iaid(0xaabbccdd).unwrap();
    client
        .set_duid_raw(
            2,
            &[
                0x00, 0x00, 0xab, 0x11, 0x5c, 0x6b, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
            ],
        )
        .unwrap();
    let lease = Dhcp6Lease::new_from_message(&client, MSG_ISSUE_24002, None, None).unwrap();
    assert!(!lease.has_address() && lease.has_pd_prefix());
}

#[rustfmt::skip]
const MSG_INFORMATION_REQUEST: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_INFORMATION_REQUEST,
    /* Transaction ID */
    0x0f, 0xb4, 0xe5,
    /* MUD URL */
    /* ORO */
    0x00, SD_DHCP6_OPTION_ORO as u8, 0x00, 0x0c,
    0x00, SD_DHCP6_OPTION_DNS_SERVER as u8,
    0x00, SD_DHCP6_OPTION_DOMAIN as u8,
    0x00, SD_DHCP6_OPTION_SNTP_SERVER as u8,
    0x00, SD_DHCP6_OPTION_INFORMATION_REFRESH_TIME as u8,
    0x00, SD_DHCP6_OPTION_NTP_SERVER as u8,
    0x00, SD_DHCP6_OPTION_INF_MAX_RT as u8,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
    /* Extra options */
    /* Elapsed time */
    0x00, SD_DHCP6_OPTION_ELAPSED_TIME as u8, 0x00, 0x02,
    0x00, 0x00,
];

#[rustfmt::skip]
const MSG_SOLICIT: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_SOLICIT,
    /* Transaction ID */
    0x0f, 0xb4, 0xe5,
    /* Rapid commit */
    0x00, SD_DHCP6_OPTION_RAPID_COMMIT as u8, 0x00, 0x00,
    /* IA_NA */
    0x00, SD_DHCP6_OPTION_IA_NA as u8, 0x00, 0x0c,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x00, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x00, /* lifetime T2 */
    /* IA_PD */
    0x00, SD_DHCP6_OPTION_IA_PD as u8, 0x00, 0x0c,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x00, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x00, /* lifetime T2 */
    /* Client FQDN */
    0x00, SD_DHCP6_OPTION_CLIENT_FQDN as u8, 0x00, 0x11,
    DHCP6_FQDN_FLAG_S,
    0x04, b'h', b'o', b's', b't', 0x03, b'l', b'a', b'b', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* User Class */
    /* Vendor Class */
    /* Vendor Options */
    /* MUD URL */
    /* ORO */
    0x00, SD_DHCP6_OPTION_ORO as u8, 0x00, 0x0a,
    0x00, SD_DHCP6_OPTION_DNS_SERVER as u8,
    0x00, SD_DHCP6_OPTION_DOMAIN as u8,
    0x00, SD_DHCP6_OPTION_SNTP_SERVER as u8,
    0x00, SD_DHCP6_OPTION_NTP_SERVER as u8,
    0x00, SD_DHCP6_OPTION_SOL_MAX_RT as u8,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
    /* Extra options */
    /* Elapsed time */
    0x00, SD_DHCP6_OPTION_ELAPSED_TIME as u8, 0x00, 0x02,
    0x00, 0x00,
];

#[rustfmt::skip]
const MSG_REQUEST: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_REQUEST,
    /* Transaction ID */
    0x00, 0x00, 0x00,
    /* Server ID */
    0x00, SD_DHCP6_OPTION_SERVERID as u8, 0x00, 0x0e,
    0x00, 0x01, 0x00, 0x01, 0x19, 0x40, 0x5c, 0x53, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
    /* IA_NA */
    0x00, SD_DHCP6_OPTION_IA_NA as u8, 0x00, 0x44,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x00, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x00, /* lifetime T2 */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xad,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xae,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    /* IA_PD */
    0x00, SD_DHCP6_OPTION_IA_PD as u8, 0x00, 0x46,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x00, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x00, /* lifetime T2 */
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* Client FQDN */
    0x00, SD_DHCP6_OPTION_CLIENT_FQDN as u8, 0x00, 0x11,
    DHCP6_FQDN_FLAG_S,
    0x04, b'h', b'o', b's', b't', 0x03, b'l', b'a', b'b', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* User Class */
    /* Vendor Class */
    /* Vendor Options */
    /* MUD URL */
    /* ORO */
    0x00, SD_DHCP6_OPTION_ORO as u8, 0x00, 0x08,
    0x00, SD_DHCP6_OPTION_DNS_SERVER as u8,
    0x00, SD_DHCP6_OPTION_DOMAIN as u8,
    0x00, SD_DHCP6_OPTION_SNTP_SERVER as u8,
    0x00, SD_DHCP6_OPTION_NTP_SERVER as u8,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
    /* Extra options */
    /* Elapsed time */
    0x00, SD_DHCP6_OPTION_ELAPSED_TIME as u8, 0x00, 0x02,
    0x00, 0x00,
];

/* RFC 3315 section 18.1.6. The DHCP6 Release message must include:
- transaction id
- server identifier
- client identifier
- all released IA with addresses included
- elapsed time (required for all messages).
All other options aren't required. */
#[rustfmt::skip]
const MSG_RELEASE: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_RELEASE,
    /* Transaction ID */
    0x00, 0x00, 0x00,
    /* Server ID */
    0x00, SD_DHCP6_OPTION_SERVERID as u8, 0x00, 0x0e,
    0x00, 0x01, 0x00, 0x01, 0x19, 0x40, 0x5c, 0x53, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
    /* IA_NA */
    0x00, SD_DHCP6_OPTION_IA_NA as u8, 0x00, 0x44,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x00, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x00, /* lifetime T2 */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xad,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xae,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    /* IA_PD */
    0x00, SD_DHCP6_OPTION_IA_PD as u8, 0x00, 0x46,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x00, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x00, /* lifetime T2 */
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x00, /* preferred lifetime */
    0x00, 0x00, 0x00, 0x00, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
    /* Extra options */
    /* Elapsed time */
    0x00, SD_DHCP6_OPTION_ELAPSED_TIME as u8, 0x00, 0x02,
    0x00, 0x00,
];

#[rustfmt::skip]
const MSG_REPLY: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_REPLY,
    /* Transaction ID */
    0x0f, 0xb4, 0xe5,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
    /* Server ID */
    0x00, SD_DHCP6_OPTION_SERVERID as u8, 0x00, 0x0e,
    0x00, 0x01, 0x00, 0x01, 0x19, 0x40, 0x5c, 0x53, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
    /* Rapid commit */
    0x00, SD_DHCP6_OPTION_RAPID_COMMIT as u8, 0x00, 0x01,
    0x00,
    /* IA_NA */
    0x00, SD_DHCP6_OPTION_IA_NA as u8, 0x00, 0x66,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x50, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x78, /* lifetime T2 */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xae,
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xad,
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    /* IA_NA (status code suboption) */
    0x00, SD_DHCP6_OPTION_STATUS_CODE as u8, 0x00, 0x1e,
    0x00, 0x00, /* status code */
    0x41, 0x6c, 0x6c, 0x20, 0x61, 0x64, 0x64, 0x72, 0x65, 0x73, 0x73, 0x65, 0x73, 0x20, 0x77, 0x65,
    0x72, 0x65, 0x20, 0x61, 0x73, 0x73, 0x69, 0x67, 0x6e, 0x65, 0x64, 0x2e, /* status message */
    /* IA_PD */
    0x00, SD_DHCP6_OPTION_IA_PD as u8, 0x00, 0x46,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x50, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x78, /* lifetime T2 */
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* DNS servers */
    0x00, SD_DHCP6_OPTION_DNS_SERVER as u8, 0x00, 0x20,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
    /* SNTP servers */
    0x00, SD_DHCP6_OPTION_SNTP_SERVER as u8, 0x00, 0x20,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04,
    /* NTP servers */
    0x00, SD_DHCP6_OPTION_NTP_SERVER as u8, 0x00, 0x37,
    /* NTP server (address suboption) */
    0x00, DHCP6_NTP_SUBOPTION_SRV_ADDR as u8, 0x00, 0x10,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05,
    /* NTP server (address suboption) */
    0x00, DHCP6_NTP_SUBOPTION_SRV_ADDR as u8, 0x00, 0x10,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06,
    /* NTP server (fqdn suboption) */
    0x00, DHCP6_NTP_SUBOPTION_SRV_FQDN as u8, 0x00, 0x0b,
    0x03, b'n', b't', b'p', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* SIP server addresses */
    0x00, SD_DHCP6_OPTION_SIP_SERVER_ADDRESS as u8, 0x00, 0x20,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08,
    /* SIP server domains */
    0x00, SD_DHCP6_OPTION_SIP_SERVER_DOMAIN_NAME as u8, 0x00, 0x0b,
    0x03, b's', b'i', b'p', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* Domain list */
    0x00, SD_DHCP6_OPTION_DOMAIN as u8, 0x00, 0x0b,
    0x03, b'l', b'a', b'b', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* Client FQDN */
    0x00, SD_DHCP6_OPTION_CLIENT_FQDN as u8, 0x00, 0x13,
    0x01, 0x06, b'c', b'l', b'i', b'e', b'n', b't', 0x03, b'l', b'a', b'b', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* Vendor specific options */
    0x00, SD_DHCP6_OPTION_VENDOR_OPTS as u8, 0x00, 0x09,
    0x00, 0x00, 0x00, 0x20, 0x00, 0xf7, 0x00, 0x01, 0x01,
];

#[rustfmt::skip]
const MSG_ADVERTISE: &[u8] = &[
    /* Message type */
    DHCP6_MESSAGE_ADVERTISE,
    /* Transaction ID */
    0x0f, 0xb4, 0xe5,
    /* Client ID */
    0x00, SD_DHCP6_OPTION_CLIENTID as u8, 0x00, 0x0e,
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
    /* Server ID */
    0x00, SD_DHCP6_OPTION_SERVERID as u8, 0x00, 0x0e,
    0x00, 0x01, 0x00, 0x01, 0x19, 0x40, 0x5c, 0x53, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
    /* Preference */
    0x00, SD_DHCP6_OPTION_PREFERENCE as u8, 0x00, 0x01,
    0xff,
    /* IA_NA */
    0x00, SD_DHCP6_OPTION_IA_NA as u8, 0x00, 0x7a,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x50, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x78, /* lifetime T2 */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xae, /* address */
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    /* IA_NA (IAADDR suboption) */
    0x00, SD_DHCP6_OPTION_IAADDR as u8, 0x00, 0x18,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x78, 0xee, 0x1c, 0xf3, 0x09, 0x3c, 0x55, 0xad, /* address */
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    /* IA_NA (status code suboption) */
    0x00, SD_DHCP6_OPTION_STATUS_CODE as u8, 0x00, 0x32,
    0x00, 0x00, /* status code */
    0x41, 0x64, 0x64, 0x72, 0x65, 0x73, 0x73, 0x28, 0x65, 0x73, 0x29, 0x20, 0x72, 0x65, 0x6e, 0x65,
    0x77, 0x65, 0x64, 0x2e, 0x20, 0x47, 0x72, 0x65, 0x65, 0x74, 0x69, 0x6e, 0x67, 0x73, 0x20, 0x66,
    0x72, 0x6f, 0x6d, 0x20, 0x70, 0x6c, 0x61, 0x6e, 0x65, 0x74, 0x20, 0x45, 0x61, 0x72, 0x74, 0x68, /* status message */
    /* IA_PD */
    0x00, SD_DHCP6_OPTION_IA_PD as u8, 0x00, 0x46,
    0x0e, 0xcf, 0xa3, 0x7d,
    0x00, 0x00, 0x00, 0x50, /* lifetime T1 */
    0x00, 0x00, 0x00, 0x78, /* lifetime T2 */
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* IA_PD (IA_PD_PREFIX suboption) */
    0x00, SD_DHCP6_OPTION_IA_PD_PREFIX as u8, 0x00, 0x19,
    0x00, 0x00, 0x00, 0x96, /* preferred lifetime */
    0x00, 0x00, 0x00, 0xb4, /* valid lifetime */
    0x40, /* prefixlen */
    0x2a, 0x02, 0x81, 0x0d, 0x98, 0x80, 0x37, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    /* DNS servers */
    0x00, SD_DHCP6_OPTION_DNS_SERVER as u8, 0x00, 0x20,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
    /* SNTP servers */
    0x00, SD_DHCP6_OPTION_SNTP_SERVER as u8, 0x00, 0x20,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04,
    /* NTP servers */
    0x00, SD_DHCP6_OPTION_NTP_SERVER as u8, 0x00, 0x37,
    /* NTP server (address suboption) */
    0x00, DHCP6_NTP_SUBOPTION_SRV_ADDR as u8, 0x00, 0x10,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05,
    /* NTP server (address suboption) */
    0x00, DHCP6_NTP_SUBOPTION_SRV_ADDR as u8, 0x00, 0x10,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06,
    /* NTP server (fqdn suboption) */
    0x00, DHCP6_NTP_SUBOPTION_SRV_FQDN as u8, 0x00, 0x0b,
    0x03, b'n', b't', b'p', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* SIP server addresses */
    0x00, SD_DHCP6_OPTION_SIP_SERVER_ADDRESS as u8, 0x00, 0x20,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    0x20, 0x01, 0x0d, 0xb8, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08,
    /* SIP server domains */
    0x00, SD_DHCP6_OPTION_SIP_SERVER_DOMAIN_NAME as u8, 0x00, 0x0b,
    0x03, b's', b'i', b'p', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* Domain list */
    0x00, SD_DHCP6_OPTION_DOMAIN as u8, 0x00, 0x0b,
    0x03, b'l', b'a', b'b', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* Client FQDN */
    0x00, SD_DHCP6_OPTION_CLIENT_FQDN as u8, 0x00, 0x13,
    0x01, 0x06, b'c', b'l', b'i', b'e', b'n', b't', 0x03, b'l', b'a', b'b', 0x05, b'i', b'n', b't', b'r', b'a', 0x00,
    /* Vendor specific options */
    0x00, SD_DHCP6_OPTION_VENDOR_OPTS as u8, 0x00, 0x09,
    0x00, 0x00, 0x00, 0x20, 0x00, 0xf7, 0x00, 0x01, 0x01,
];
const CLIENT_ID: &[u8] = &[
    0x00, 0x02, 0x00, 0x00, 0xab, 0x11, 0x61, 0x77, 0x40, 0xde, 0x13, 0x42, 0xc3, 0xa2,
];
const SERVER_ID: &[u8] = &[
    0x00, 0x01, 0x00, 0x01, 0x19, 0x40, 0x5c, 0x53, 0x78, 0x2b, 0xcb, 0xb3, 0x6d, 0x53,
];

/// Neither the transaction ID, unless the test sets it, nor the elapsed time at the end are known.
fn verify(packet: &[u8], expected: &[u8], with_transaction_id: bool) {
    let known = if with_transaction_id { 0 } else { 4 }..expected.len() - 2;
    assert_eq!(packet.len(), expected.len());
    assert_eq!(packet[0], expected[0]);
    assert_eq!(packet[known.clone()], expected[known]);
}

fn test_lease_common(client: &Dhcp6Client<Test>) {
    let lease = client.get_lease().unwrap();
    assert_eq!(lease.clientid.as_deref(), Some(CLIENT_ID));
    assert_eq!(lease.get_domains().unwrap(), ["lab.intra"]);
    assert_eq!(lease.get_fqdn(), Ok("client.lab.intra"));
    let base = |n: u16| Ipv6Addr::new(0x2001, 0xdb8, 0xdead, 0xbeef, 0, 0, 0, n);
    assert_eq!(lease.get_dns().unwrap(), [base(1), base(2)]);
    assert_eq!(lease.sntp, [base(3), base(4)]);
    assert_eq!(lease.get_ntp_addrs().unwrap(), [base(5), base(6)]);
    assert_eq!(lease.get_ntp_fqdn().unwrap(), ["ntp.intra"]);
    assert_eq!(lease.get_sip_addrs().unwrap(), [base(7), base(8)]);
    assert_eq!(lease.get_sip_domains().unwrap(), ["sip.intra"]);
    assert_eq!(
        *lease.get_vendor_options().unwrap()[0],
        Dhcp6Option {
            enterprise_identifier: 32,
            option: 247,
            data: vec![1]
        }
    );
}

fn test_lease_managed(client: &Dhcp6Client<Test>) {
    let lease = client.get_lease().unwrap();
    assert_eq!(lease.serverid.as_deref(), Some(SERVER_ID));
    assert!(lease.has_address() && lease.has_pd_prefix());

    let expected = |address, prefixlen| Dhcp6Address {
        address: addr(address),
        prefixlen,
        lifetime_preferred: 150 * USEC_PER_SEC,
        lifetime_valid: 180 * USEC_PER_SEC,
    };
    let addresses: Vec<_> = lease.addresses().copied().collect();
    assert_eq!(
        addresses,
        [
            expected("2001:db8:dead:beef:78ee:1cf3:93c:55ad", 0),
            expected("2001:db8:dead:beef:78ee:1cf3:93c:55ae", 0)
        ]
    );
    let prefixes: Vec<_> = lease.pd_prefixes().copied().collect();
    assert_eq!(
        prefixes,
        [
            expected("2a02:810d:9880:37c0::", 64),
            expected("2a02:810d:9880:37c1::", 64)
        ]
    );

    test_lease_common(client);
}

#[test]
fn dhcp6_client() {
    let mut m = Test::new();
    m.event
        .add_time_relative(
            libc::CLOCK_BOOTTIME,
            30 * USEC_PER_SEC,
            0,
            Rc::new(|_, _, _| panic!("timeout")),
        )
        .unwrap();

    let client = Dhcp6Client::<Test>::new();
    client.attach_event(0).unwrap();
    client.set_ifindex(42).unwrap();
    client.set_local_address(LOCAL_ADDRESS).unwrap();
    client.set_fqdn(Some("host.lab.intra")).unwrap();
    client.set_iaid(IA_ID).unwrap();
    client.set_send_release(true);
    client.set_duid_raw(2, &CLIENT_ID[2..]).unwrap();
    for option in [
        SD_DHCP6_OPTION_DNS_SERVER,
        SD_DHCP6_OPTION_DOMAIN,
        SD_DHCP6_OPTION_NTP_SERVER,
        SD_DHCP6_OPTION_SNTP_SERVER,
    ] {
        client.set_request_option(option).unwrap();
    }
    client.set_information_request(true).unwrap();

    let sent = Rc::new(Cell::new(0));
    let server = Rc::new(RefCell::new(None::<File>));
    let (sent2, server2, client2) = (sent.clone(), server.clone(), Rc::downgrade(&client));
    HOOK.set(Some(Hook {
        bind: Rc::new(move |ifindex, address| {
            assert_eq!((ifindex, address), (42, LOCAL_ADDRESS));
            let (a, b) = socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
            .unwrap();
            *server.borrow_mut() = Some(b.into());
            Ok(a)
        }),
        send: Rc::new(move |address, packet| {
            assert_eq!(address, addr("ff02::1:2"));
            let reply = match sent2.get() {
                0 => {
                    verify(packet, MSG_INFORMATION_REQUEST, true);
                    MSG_REPLY
                }
                1 => {
                    verify(packet, MSG_SOLICIT, true);
                    MSG_ADVERTISE
                }
                2 => {
                    let client = client2.upgrade().unwrap();
                    test_lease_managed(&client);
                    assert_eq!(client.get_lease().unwrap().preference, 0xff);
                    client.set_transaction_id(MSG_REPLY);
                    verify(packet, MSG_REQUEST, false);
                    MSG_REPLY
                }
                3 => {
                    verify(packet, MSG_RELEASE, false);
                    // Nobody waits for this one.
                    MSG_REPLY
                }
                4 => {
                    verify(packet, MSG_SOLICIT, true);
                    MSG_REPLY
                }
                n => panic!("message {n}"),
            };
            server2
                .borrow_mut()
                .as_mut()
                .unwrap()
                .write_all(reply)
                .unwrap();
            sent2.set(sent2.get() + 1);
            Ok(())
        }),
    }));

    let states = Rc::new(RefCell::new(Vec::new()));
    let (sent2, states2) = (sent.clone(), states.clone());
    client.set_state_callback(Some(Rc::new(move |_, client, state| {
        assert_eq!(client.get_state(), state);
        states2.borrow_mut().push(state.as_str());
    })));
    client.set_callback(Some(Rc::new(move |m, client, event| {
        match (event, sent2.get()) {
            (Dhcp6ClientEvent::Stop, _) => {}
            (Dhcp6ClientEvent::InformationRequest, 1) => {
                test_lease_common(client);
                client.set_information_request(false).unwrap();
                client.start(m).unwrap();
                client.set_transaction_id(MSG_ADVERTISE);
            }
            (Dhcp6ClientEvent::IpAcquire, 3) => {
                test_lease_managed(client);
                client.stop(m);
                client.start(m).unwrap();
                client.set_transaction_id(MSG_REPLY);
            }
            (Dhcp6ClientEvent::IpAcquire, 5) => {
                test_lease_managed(client);
                m.exit = true;
            }
            e => panic!("{e:?}"),
        }
    })));

    client.start(&mut m).unwrap();
    client.set_transaction_id(MSG_REPLY);
    while !m.exit {
        sd_event::run(&mut m, USEC_INFINITY).unwrap();
    }
    assert_eq!(sent.get(), 5);
    assert_eq!(client.get_state(), Dhcp6State::Bound);
    #[rustfmt::skip]
    assert_eq!(*states.borrow(), [
        "information-request", "stopped", "solicitation", "request", "bound", "stopping", "stopped", "solicitation", "bound",
    ]);

    client.set_send_release(false);
    client.stop(&mut m);
    assert!(!client.is_running() && client.get_lease().is_err());
    HOOK.set(None);
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_dhcp6_client() {
    sd_basic::log::fuzz_setup_logging();
    let server = Rc::new(RefCell::new(None::<File>));
    let server2 = server.clone();
    HOOK.set(Some(Hook {
        bind: Rc::new(move |_, _| {
            let (a, b) = socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
            .unwrap();
            *server2.borrow_mut() = Some(b.into());
            Ok(a)
        }),
        send: Rc::new(|_, _| Ok(())),
    }));

    Target::new("fuzz-dhcp6-client").run(|data| {
        let mut m = Test::new();
        let client = Dhcp6Client::<Test>::new();
        client.attach_event(0).unwrap();
        client.set_ifindex(42).unwrap();
        client.set_local_address(LOCAL_ADDRESS).unwrap();
        client.set_duid_raw(2, &CLIENT_ID[2..]).unwrap();
        client.set_fqdn(Some("example.com")).unwrap();
        client
            .set_request_mud_url("https://www.example.com/mudfile.json")
            .unwrap();
        client
            .set_request_user_class(&["u1", "u2", "u3"].map(String::from))
            .unwrap();
        client
            .set_request_vendor_class(&["v1", "v2", "v3"].map(String::from))
            .unwrap();
        client
            .set_prefix_delegation_hint(48, Some(addr("3ffe:501:ffff::")))
            .unwrap();
        client
            .add_vendor_option(Some(&Dhcp6Option::new(123, b"hogehoge", 12345)))
            .unwrap();
        client
            .add_vendor_option(Some(&Dhcp6Option::new(456, b"foobar", 45678)))
            .unwrap();

        for state in [
            Dhcp6State::InformationRequest,
            Dhcp6State::Solicitation,
            Dhcp6State::Request,
        ] {
            client
                .set_information_request(state == Dhcp6State::InformationRequest)
                .unwrap();
            client.start(&mut m).unwrap();
            client.state.set(state);
            if data.len() >= DHCP6_MESSAGE_HEADER_SIZE {
                client.set_transaction_id(data);
            }
            if state != Dhcp6State::Request {
                client.send_message(&mut m).unwrap();
            }
            server
                .borrow_mut()
                .as_mut()
                .unwrap()
                .write_all(data)
                .unwrap();
            sd_event::run(&mut m, USEC_INFINITY).unwrap();
            if state != Dhcp6State::InformationRequest && client.get_lease().is_ok() {
                client.state.set(Dhcp6State::Request);
                let _ = client.send_message(&mut m);
            }
            client.stop(&mut m);
        }
    });
    HOOK.set(None);
}
