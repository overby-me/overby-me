use sd_basic::conf_parser::ParseContext;

use super::*;
use crate::testing::may_change_kernel;
use crate::tests::{hex, in_own_network, in_own_process};

const REMOTE: u16 = 815;

/// Using the socket loads the module.
fn has_nf_tables() -> bool {
    std::path::Path::new("/sys/module/nf_tables").exists() || may_change_kernel()
}

fn addr(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn nfproto() {
    for name in ["arp", "bridge", "inet", "ip", "ip6", "netdev"] {
        assert_eq!(
            nfproto_from_string(name).and_then(nfproto_to_string),
            Some(name)
        );
    }
    assert_eq!(
        (
            nfproto_from_string("ip4"),
            nfproto_to_string(0),
            nfproto_is_valid(0)
        ),
        (None, None, true)
    );
    assert!(!nfproto_is_valid(4));
}

#[test]
fn ranges_end_after_the_last_address() {
    let range = |a, prefixlen| ip_range(addr(a), prefixlen).unwrap();
    assert_eq!(range("10.1.2.3", 8), (vec![10, 0, 0, 0], vec![11, 0, 0, 0]));
    assert_eq!(
        range("255.1.2.3", 24),
        (vec![255, 1, 2, 0], vec![255, 1, 3, 0])
    );
    assert_eq!(
        range("255.255.255.3", 24),
        (vec![255, 255, 255, 0], vec![0; 4])
    );
    assert_eq!(
        range("fe80::1:2:3:4", 64),
        (octets(addr("fe80::")), octets(addr("fe80:0:0:1::")))
    );
}

/// The batches that upstream's test-firewall-util and test-nft-set send are in the file, one in a line, with the
/// numbers that are different every time set to 0.
#[test]
fn messages_are_those_of_upstream() {
    if !has_nf_tables() {
        return;
    }
    if !in_own_process("firewall_util::tests::messages_are_those_of_upstream") {
        return;
    }
    let nfnl = &Netlink::open_nfnl().unwrap();
    let (tcp, table) = (libc::IPPROTO_TCP, NFT_TABLE_NAME.as_str());
    let del_table = |family| vec![Message::new_nft_table(nfnl, false, family, table).unwrap()];
    let init = |family| init_family_messages(nfnl, family).unwrap();
    let masquerade = |add, a, prefixlen| {
        let (a, set) = (addr(a), NFT_SYSTEMD_MASQ_SET_NAME);
        vec![iprange_message(nfnl, add, family_of(a), table, set, a, prefixlen).unwrap()]
    };
    let dnat = |add, a, previous: Option<&str>| {
        local_dnat_messages(nfnl, add, tcp, 4711, addr(a), REMOTE, previous.map(addr)).unwrap()
    };
    let element = |add, nfproto, set, key: &[u8]| {
        vec![nft_modify_elements(nfnl, add, nfproto, "t", set, &[(key, None, 0)]).unwrap()]
    };
    let batches = [
        del_table(2),
        del_table(10),
        masquerade(true, "10.1.2.3", 32),
        init(2),
        masquerade(true, "10.1.2.3", 32),
        masquerade(true, "10.0.2.0", 28),
        masquerade(false, "10.0.2.0", 28),
        masquerade(false, "10.1.2.3", 32),
        dnat(true, "1.2.3.4", None),
        dnat(true, "1.2.3.4", Some("1.2.3.4")),
        dnat(true, "1.2.3.5", Some("1.2.3.4")),
        dnat(false, "1.2.3.5", None),
        masquerade(true, "dead::beef", 128),
        init(10),
        masquerade(true, "dead::beef", 128),
        masquerade(false, "dead::beef", 128),
        masquerade(true, "dead::beef", 64),
        masquerade(false, "dead::beef", 64),
        dnat(true, "dead::beef", None),
        dnat(true, "1c3::c01d", Some("dead::beef")),
        dnat(false, "1c3::c01d", None),
        del_table(2),
        del_table(10),
        element(true, NFPROTO_INET, "c", &7u64.to_ne_bytes()),
        element(false, NFPROTO_INET, "c", &7u64.to_ne_bytes()),
        element(true, NFPROTO_BRIDGE, "u", &258u32.to_ne_bytes()),
        element(true, NFPROTO_IPV4, "a", &octets(addr("192.0.2.1"))),
        element(true, NFPROTO_IPV6, "a", &octets(addr("2001:db8::1"))),
        vec![iprange_message(nfnl, false, NFPROTO_NETDEV, "t", "n", addr("10.1.2.3"), 8).unwrap()],
        vec![iprange_message(nfnl, true, NFPROTO_ARP, "t", "n", addr("2001:db8::"), 32).unwrap()],
    ];
    let dump = |m: &Message| {
        let mut data = m.data().to_vec();
        data[8..12].fill(0);
        if !matches!(m.message_type(), NFNL_MSG_BATCH_BEGIN | NFNL_MSG_BATCH_END) {
            data[18..20].fill(0);
        }
        hex(&data)
    };
    let expected: Vec<&str> = include_str!("firewall-batches.txt").lines().collect();
    assert_eq!(batches.len(), expected.len());
    for (mut batch, expected) in batches.into_iter().zip(expected) {
        let (begin, end, serials) = nfnl.nfnl_seal_batch(&mut batch).unwrap();
        assert_eq!(serials.len(), batch.len() + 2);
        let all: Vec<String> = [&begin]
            .into_iter()
            .chain(&batch)
            .chain([&end])
            .map(dump)
            .collect();
        assert_eq!(all.join(" "), expected);
    }
}

/// Upstream's test-firewall-util.
#[test]
fn masquerade_and_dnat() {
    if !in_own_network("firewall_util::tests::masquerade_and_dnat") {
        return;
    }
    let nfnl = &Netlink::open_nfnl().unwrap();
    // There is none.
    if let Err(e) = fw_nftables_del_table(nfnl, libc::AF_INET) {
        println!("cannot use nftables, skipping: {e}");
        return;
    }
    fw_nftables_del_table(nfnl, libc::AF_INET6).unwrap();
    assert_eq!(
        fw_nftables_del_table(nfnl, libc::AF_UNIX),
        Err(Errno::EINVAL)
    );

    let tcp = libc::IPPROTO_TCP;
    let v6 = [
        ("dead::beef", 128),
        ("dead::beef", 64),
        ("1:203:405:607:809:a0b:c0d:e0f", 77),
    ];
    let v4 = [("10.1.2.3", 32), ("10.0.2.0", 28), ("255.255.255.255", 1)];
    for (networks, [u1, u2]) in [
        (v6, ["dead::beef", "1c3::c01d"]),
        (v4, ["1.2.3.4", "1.2.3.5"]),
    ] {
        for (a, prefixlen) in networks {
            for add in [true, false] {
                fw_nftables_add_masquerade(nfnl, add, addr(a), prefixlen).unwrap();
            }
        }
        let (u1, u2) = (addr(u1), addr(u2));
        fw_nftables_add_local_dnat(nfnl, true, tcp, 4711, u1, REMOTE, None).unwrap();
        fw_nftables_add_local_dnat(nfnl, true, tcp, 4711, u1, REMOTE, None).unwrap();
        // The port is taken.
        assert_eq!(
            fw_nftables_add_local_dnat(nfnl, true, tcp, 4711, u2, REMOTE, None),
            Err(Errno::EEXIST)
        );
        fw_nftables_add_local_dnat(nfnl, true, tcp, 4711, u2, REMOTE, Some(u1)).unwrap();
        fw_nftables_add_local_dnat(nfnl, false, tcp, 4711, u2, REMOTE, None).unwrap();
        fw_nftables_del_table(nfnl, family_of(u1)).unwrap();
        // The table is made again.
        fw_nftables_add_local_dnat(nfnl, true, libc::IPPROTO_UDP, 53, u1, 1053, Some(u2)).unwrap();
    }

    assert_eq!(
        fw_nftables_add_masquerade(nfnl, true, addr("10.1.2.0"), 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        fw_nftables_add_masquerade(nfnl, true, addr("fc00::"), 7),
        Err(Errno::EINVAL)
    );
    let dnat = |protocol, local, remote| {
        fw_nftables_add_local_dnat(nfnl, true, protocol, local, v4_any(), remote, None)
    };
    assert_eq!(dnat(libc::IPPROTO_ICMP, 1, 1), Err(Errno::EPROTONOSUPPORT));
    assert_eq!(dnat(tcp, 0, 1), Err(Errno::EINVAL));
    assert_eq!(dnat(tcp, 1, 0), Err(Errno::EINVAL));
}

fn v4_any() -> IpAddr {
    addr("192.0.2.1")
}

/// What NFTSet= does, with sets that `nft` would have made.
#[test]
fn elements_of_sets() {
    if !in_own_network("firewall_util::tests::elements_of_sets") {
        return;
    }
    let nfnl = &Netlink::open_nfnl().unwrap();
    let set = |name, flags, klen: u32| {
        let mut m = Message::new_nft_set(nfnl, true, NFPROTO_INET, "t", name, 0, klen).unwrap();
        append_be32(
            &mut m,
            &[(NFTA_SET_FLAGS, flags), (NFTA_SET_KEY_TYPE, TYPE_IPADDR)],
        )
        .unwrap();
        m
    };
    let table = Message::new_nft_table(nfnl, true, NFPROTO_INET, "t").unwrap();
    let mut batch = [
        table,
        set("addr4", 0, 4),
        set("network6", NFT_SET_INTERVAL, 16),
        set("cgroup", 0, 8),
    ];
    if let Err(e) = nfnl.nfnl_call_batch(&mut batch, 0) {
        println!("cannot use nftables, skipping: {e}");
        return;
    }

    for add in [true, false] {
        nft_set_element_modify_ip(nfnl, add, NFPROTO_INET, "t", "addr4", v4_any()).unwrap();
        nft_set_element_modify_iprange(
            nfnl,
            add,
            NFPROTO_INET,
            "t",
            "network6",
            addr("2001:db8::1"),
            64,
        )
        .unwrap();
        nft_set_element_modify_any(nfnl, add, NFPROTO_INET, "t", "cgroup", &7u64.to_ne_bytes())
            .unwrap();
    }
    let long = "t".repeat(256);
    // The errors are in the replies to our message.
    let any = |add, nfproto, table, set, len| {
        nft_set_element_modify_any(nfnl, add, nfproto, table, set, &[1; 8][..len])
    };
    assert_eq!(
        any(false, NFPROTO_INET, "t", "cgroup", 8),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        any(true, NFPROTO_INET, "t", "no-such-set", 8),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        any(true, NFPROTO_IPV4, "t", "cgroup", 8),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        any(true, NFPROTO_INET, "t", "cgroup", 4),
        Err(Errno::EINVAL)
    );
    // These are never sent.
    assert_eq!(any(true, 4, "t", "cgroup", 8), Err(Errno::EINVAL));
    assert_eq!(
        any(true, NFPROTO_INET, &long, "cgroup", 8),
        Err(Errno::EINVAL)
    );
    // The connection works afterwards.
    any(true, NFPROTO_INET, "t", "cgroup", 8).unwrap();
}

/// Without privileges the error is in the reply to the beginning of the batch.
#[test]
fn unprivileged() {
    // SAFETY: plain query.
    let is_root = unsafe { libc::geteuid() } == 0;
    if is_root || !has_nf_tables() {
        return;
    }
    let nfnl = Netlink::open_nfnl().unwrap();
    assert_eq!(
        nft_set_element_modify_any(&nfnl, true, NFPROTO_INET, "t", "s", &[1; 8]),
        Err(Errno::EPERM)
    );
}

#[test]
fn parse_nft_set() {
    let parse = |ltype, rvalue: &str, data: &mut Vec<NftSet>| {
        let c = ParseContext {
            unit: None,
            filename: "test",
            line: 1,
            section: None,
            section_line: 1,
            lvalue: "NFTSet",
            ltype,
            rvalue,
        };
        config_parse_nft_set(&c, data)
    };
    let set = |source, nfproto, table: &str, set: &str| NftSet {
        source,
        nfproto,
        table: table.into(),
        set: set.into(),
    };
    let address = set(NftSetSource::Address, NFPROTO_INET, "sd_test", "addr4");
    let user = set(NftSetSource::User, NFPROTO_IPV4, "t", "a/b");

    let mut data = Vec::new();
    let list = "address:inet:sd_test:addr4 \"prefix:ip6:x:y\"";
    assert_eq!(parse(NFT_SET_PARSE_NETWORK, list, &mut data), Ok(true));
    assert_eq!(
        data,
        [
            address.clone(),
            set(NftSetSource::Prefix, NFPROTO_IPV6, "x", "y")
        ]
    );
    data.truncate(1);

    // What comes before the bad one counts.
    assert_eq!(
        parse(
            NFT_SET_PARSE_CGROUP,
            "user:ip:t:a/b address:ip:t:s",
            &mut data
        ),
        Ok(false)
    );
    assert_eq!(data, [address, user.clone()]);
    data.remove(0);
    for bad in [
        "user",
        "user:ip:t",
        "user:ip:t:s:more",
        "user:ip4:t:s",
        "user:ip:1t:s",
        "user:ip:t:s-s",
        "user:ip::s",
        "'user",
    ] {
        assert_eq!(
            parse(NFT_SET_PARSE_CGROUP, bad, &mut data),
            Ok(false),
            "{bad}"
        );
        assert_eq!(data, std::slice::from_ref(&user), "{bad}");
    }
    assert_eq!(parse(NFT_SET_PARSE_CGROUP, "", &mut data), Ok(true));
    assert_eq!(data, []);
}
