//! `src/shared/firewall-util.c`: masquerading and forwarding of ports with a table of our own in nftables, and NFTSet=,
//! which adds addresses, cgroups and the like to sets that somebody else has made.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use sd_basic::conf_parser::ParseContext;
use sd_basic::env_util::secure_getenv;
use sd_basic::escape::cescape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::in_addr_util::in_addr_prefix_range;
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::nft_identifier_valid;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::{Errno, Result, conf_log, string_table};

use crate::linux::*;
pub use crate::netlink_message_nfnl::nfproto_is_valid;
use crate::netlink_types_nfnl::*;
use crate::{Message, Netlink};

const NFT_SYSTEMD_MASQ_SET_NAME: &str = "masq_saddr";

const NFNL_DEFAULT_TIMEOUT_USECS: Usec = USEC_PER_SEC;

const UDP_DPORT_OFFSET: u32 = 2;

// Where the addresses are in the headers of packets.
const IPHDR_SADDR: u32 = 12;
const IPHDR_DADDR: u32 = 16;
const IP6_HDR_SRC: u32 = 8;
const IP6_HDR_DST: u32 = 24;

const LOOPBACK_IFINDEX: u32 = 1;

// These are for test-firewall-util.
static NFT_TABLE_NAME: LazyLock<String> = LazyLock::new(|| {
    secure_getenv("SYSTEMD_FIREWALL_UTIL_NFT_TABLE_NAME").unwrap_or("io.systemd.nat".into())
});
static DNAT_MAP_NAME: LazyLock<String> = LazyLock::new(|| {
    secure_getenv("SYSTEMD_FIREWALL_UTIL_DNAT_MAP_NAME").unwrap_or("map_port_ipport".into())
});

fn check_family(family: i32) -> Result {
    if matches!(family, libc::AF_INET | libc::AF_INET6) {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

/// The address family, which is also the `NFPROTO_*` of the tables for it.
fn family_of(a: IpAddr) -> i32 {
    if a.is_ipv4() {
        NFPROTO_IPV4
    } else {
        NFPROTO_IPV6
    }
}

fn octets(a: IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// Appends an expression to a rule.
fn nfnl_add_expr(
    m: &mut Message,
    name: &str,
    content: impl FnOnce(&mut Message) -> Result,
) -> Result {
    m.open_array(NFTA_LIST_ELEM)?;
    m.open_container_union(NFTA_EXPR_DATA, name)?;
    content(m)?;
    m.close_container()?;
    m.close_container()
}

fn append_be32(m: &mut Message, attributes: &[(u16, u32)]) -> Result {
    attributes
        .iter()
        .try_for_each(|(attr_type, value)| m.append_u32(*attr_type, value.to_be()))
}

fn nfnl_add_expr_fib(m: &mut Message, nft_fib_flags: u32, result: u32, dreg: u32) -> Result {
    nfnl_add_expr(m, "fib", |m| {
        append_be32(
            m,
            &[
                (NFTA_FIB_FLAGS, nft_fib_flags),
                (NFTA_FIB_RESULT, result),
                (NFTA_FIB_DREG, dreg),
            ],
        )
    })
}

fn nfnl_add_expr_meta(m: &mut Message, key: u32, dreg: u32) -> Result {
    nfnl_add_expr(m, "meta", |m| {
        append_be32(m, &[(NFTA_META_KEY, key), (NFTA_META_DREG, dreg)])
    })
}

fn nfnl_add_expr_payload(m: &mut Message, base: u32, offset: u32, len: u32, dreg: u32) -> Result {
    nfnl_add_expr(m, "payload", |m| {
        append_be32(
            m,
            &[
                (NFTA_PAYLOAD_DREG, dreg),
                (NFTA_PAYLOAD_BASE, base),
                (NFTA_PAYLOAD_OFFSET, offset),
                (NFTA_PAYLOAD_LEN, len),
            ],
        )
    })
}

/// Goes on with the rule if the content of the register is in the set. Of maps the value is stored.
fn nfnl_add_expr_lookup(m: &mut Message, set_name: &str, sreg: u32, dreg: Option<u32>) -> Result {
    nfnl_add_expr(m, "lookup", |m| {
        m.append_string(NFTA_LOOKUP_SET, set_name)?;
        append_be32(m, &[(NFTA_LOOKUP_SREG, sreg)])?;
        dreg.map_or(Ok(()), |dreg| append_be32(m, &[(NFTA_LOOKUP_DREG, dreg)]))
    })
}

fn nfnl_add_expr_cmp(m: &mut Message, cmp_op: u32, sreg: u32, data: &[u8]) -> Result {
    nfnl_add_expr(m, "cmp", |m| {
        append_be32(m, &[(NFTA_CMP_OP, cmp_op), (NFTA_CMP_SREG, sreg)])?;
        m.append_container_data(NFTA_CMP_DATA, NFTA_DATA_VALUE, data)
    })
}

fn nfnl_add_expr_bitwise(
    m: &mut Message,
    sreg: u32,
    dreg: u32,
    and: [u8; 4],
    xor: [u8; 4],
) -> Result {
    nfnl_add_expr(m, "bitwise", |m| {
        append_be32(
            m,
            &[
                (NFTA_BITWISE_SREG, sreg),
                (NFTA_BITWISE_DREG, dreg),
                (NFTA_BITWISE_LEN, 4),
            ],
        )?;
        m.append_container_data(NFTA_BITWISE_MASK, NFTA_DATA_VALUE, &and)?;
        m.append_container_data(NFTA_BITWISE_XOR, NFTA_DATA_VALUE, &xor)
    })
}

fn nfnl_add_expr_dnat(m: &mut Message, family: i32, areg: u32, preg: u32) -> Result {
    nfnl_add_expr(m, "nat", |m| {
        append_be32(
            m,
            &[
                (NFTA_NAT_TYPE, NFT_NAT_DNAT),
                (NFTA_NAT_FAMILY, family as u32),
                (NFTA_NAT_REG_ADDR_MIN, areg),
                (NFTA_NAT_REG_PROTO_MIN, preg),
            ],
        )
    })
}

fn nfnl_add_expr_masq(m: &mut Message) -> Result {
    m.open_array(NFTA_LIST_ELEM)?;
    m.append_string(NFTA_EXPR_NAME, "masq")?;
    m.close_container()
}

fn new_rule(
    nfnl: &Netlink,
    family: i32,
    chain: &str,
    expressions: impl FnOnce(&mut Message) -> Result,
) -> Result<Message> {
    let mut m = Message::new_nft_rule(nfnl, true, family, &NFT_TABLE_NAME, chain)?;
    m.open_container(NFTA_RULE_EXPRESSIONS)?;
    expressions(&mut m)?;
    m.close_container()?;
    Ok(m)
}

/// `ip saddr @masq_saddr masquerade`
fn new_masq_rule(nfnl: &Netlink, family: i32, chain: &str) -> Result<Message> {
    let (offset, len) = if family == libc::AF_INET {
        (IPHDR_SADDR, 4)
    } else {
        (IP6_HDR_SRC, 16)
    };
    new_rule(nfnl, family, chain, |m| {
        nfnl_add_expr_payload(m, NFT_PAYLOAD_NETWORK_HEADER, offset, len, NFT_REG32_01)?;
        nfnl_add_expr_lookup(m, NFT_SYSTEMD_MASQ_SET_NAME, NFT_REG32_01, None)?;
        nfnl_add_expr_masq(m)
    })
}

/// `dnat ip addr . port to meta l4proto . th dport map @map_port_ipport`
fn add_dnat_by_map(m: &mut Message, family: i32) -> Result {
    nfnl_add_expr_meta(m, NFT_META_L4PROTO, NFT_REG32_01)?;
    nfnl_add_expr_payload(
        m,
        NFT_PAYLOAD_TRANSPORT_HEADER,
        UDP_DPORT_OFFSET,
        2,
        NFT_REG32_02,
    )?;
    // This replaces protocol and port by the new address and port.
    nfnl_add_expr_lookup(m, &DNAT_MAP_NAME, NFT_REG32_01, Some(NFT_REG32_01))?;
    let proto_reg = if family == libc::AF_INET {
        NFT_REG32_02
    } else {
        NFT_REG32_05
    };
    nfnl_add_expr_dnat(m, family, NFT_REG32_01, proto_reg)
}

/// `fib daddr type local dnat ...`
fn new_dnat_rule_pre(nfnl: &Netlink, family: i32, chain: &str) -> Result<Message> {
    new_rule(nfnl, family, chain, |m| {
        nfnl_add_expr_fib(m, NFTA_FIB_F_DADDR, NFT_FIB_RESULT_ADDRTYPE, NFT_REG32_01)?;
        nfnl_add_expr_cmp(
            m,
            NFT_CMP_EQ,
            NFT_REG32_01,
            &u32::from(RTN_LOCAL).to_ne_bytes(),
        )?;
        add_dnat_by_map(m, family)
    })
}

/// `ip daddr != 127.0.0.1/8 oif lo dnat ...`
fn new_dnat_rule_out(nfnl: &Netlink, family: i32, chain: &str) -> Result<Message> {
    new_rule(nfnl, family, chain, |m| {
        if family == libc::AF_INET {
            nfnl_add_expr_payload(m, NFT_PAYLOAD_NETWORK_HEADER, IPHDR_DADDR, 4, NFT_REG32_01)?;
            nfnl_add_expr_bitwise(m, NFT_REG32_01, NFT_REG32_01, [255, 0, 0, 0], [0; 4])?;
            nfnl_add_expr_cmp(
                m,
                NFT_CMP_NEQ,
                NFT_REG32_01,
                &Ipv4Addr::new(127, 0, 0, 0).octets(),
            )?;
        } else {
            nfnl_add_expr_payload(m, NFT_PAYLOAD_NETWORK_HEADER, IP6_HDR_DST, 16, NFT_REG32_01)?;
            nfnl_add_expr_cmp(m, NFT_CMP_NEQ, NFT_REG32_01, &Ipv6Addr::LOCALHOST.octets())?;
        }
        nfnl_add_expr_meta(m, NFT_META_OIF, NFT_REG32_01)?;
        nfnl_add_expr_cmp(m, NFT_CMP_EQ, NFT_REG32_01, &LOOPBACK_IFINDEX.to_ne_bytes())?;
        add_dnat_by_map(m, family)
    })
}

/// With flags, the type of the keys and their length.
fn nft_new_set(
    nfnl: &Netlink,
    family: i32,
    set_name: &str,
    set_id: u32,
    (flags, key_type, klen): (u32, u32, u32),
) -> Result<Message> {
    let mut m = Message::new_nft_set(nfnl, true, family, &NFT_TABLE_NAME, set_name, set_id, klen)?;
    if flags != 0 {
        append_be32(&mut m, &[(NFTA_SET_FLAGS, flags)])?;
    }
    append_be32(&mut m, &[(NFTA_SET_KEY_TYPE, key_type)])?;
    Ok(m)
}

fn nft_new_map(
    nfnl: &Netlink,
    family: i32,
    set_name: &str,
    set_id: u32,
    (flags, key_type, klen): (u32, u32, u32),
    (dtype, dlen): (u32, u32),
) -> Result<Message> {
    let mut m = nft_new_set(
        nfnl,
        family,
        set_name,
        set_id,
        (flags | NFT_SET_MAP, key_type, klen),
    )?;
    append_be32(
        &mut m,
        &[(NFTA_SET_DATA_TYPE, dtype), (NFTA_SET_DATA_LEN, dlen)],
    )?;
    Ok(m)
}

/// An element of a set: its key, its data and flags.
type Element<'a> = (&'a [u8], Option<&'a [u8]>, u32);

/// `nft_add_element()` and `nft_del_element()`
fn nft_modify_elements(
    nfnl: &Netlink,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    elements: &[Element<'_>],
) -> Result<Message> {
    let mut m = Message::new_nft_setelems(nfnl, add, nfproto, table, set)?;
    m.open_container(NFTA_SET_ELEM_LIST_ELEMENTS)?;
    for (index, (key, data, flags)) in (0u16..).zip(elements) {
        m.append_nft_setelem(index, key, *data, *flags)?;
    }
    m.close_container()?;
    Ok(m)
}

// How the program nft names types, so that it can show what is in our sets.
const TYPE_BITS: u32 = 6;
const TYPE_IPADDR: u32 = 7;
const TYPE_IP6ADDR: u32 = 8;
const TYPE_INET_PROTOCOL: u32 = 12;
const TYPE_INET_SERVICE: u32 = 13;

const fn concat_types2(a: u32, b: u32) -> u32 {
    a << TYPE_BITS | b
}

/// To create the table with its chains, rules, set and map.
fn init_family_messages(nfnl: &Netlink, family: i32) -> Result<Vec<Message>> {
    let table: &str = &NFT_TABLE_NAME;
    let chain = |name, hook, prio| {
        Message::new_nft_basechain(nfnl, true, family, table, name, "nat", hook, prio)
    };
    let (ip_type, ip_type_size) = if family == libc::AF_INET {
        (TYPE_IPADDR, 4)
    } else {
        (TYPE_IP6ADDR, 16)
    };
    // In a concatenation, elements are rounded up to 4 bytes.
    let port_key = (
        0,
        concat_types2(TYPE_INET_PROTOCOL, TYPE_INET_SERVICE),
        4 * 2,
    );
    let port_data = (concat_types2(ip_type, TYPE_INET_SERVICE), ip_type_size + 4);
    Ok(vec![
        Message::new_nft_table(nfnl, true, family, table)?,
        chain("prerouting", NF_INET_PRE_ROUTING, NF_IP_PRI_NAT_DST + 1)?,
        chain("output", NF_INET_LOCAL_OUT, NF_IP_PRI_NAT_DST + 1)?,
        chain("postrouting", NF_INET_POST_ROUTING, NF_IP_PRI_NAT_SRC + 1)?,
        nft_new_set(
            nfnl,
            family,
            NFT_SYSTEMD_MASQ_SET_NAME,
            1,
            (NFT_SET_INTERVAL, ip_type, ip_type_size),
        )?,
        nft_new_map(nfnl, family, &DNAT_MAP_NAME, 2, port_key, port_data)?,
        new_dnat_rule_pre(nfnl, family, "prerouting")?,
        new_dnat_rule_out(nfnl, family, "output")?,
        new_masq_rule(nfnl, family, "postrouting")?,
    ])
}

fn fw_nftables_init_family(nfnl: &Netlink, family: i32) -> Result {
    let mut messages = init_family_messages(nfnl, family)?;
    match nfnl.nfnl_call_batch(&mut messages, NFNL_DEFAULT_TIMEOUT_USECS) {
        // It has everything already then.
        Err(Errno::EEXIST) => Ok(()),
        r => r,
    }
}

/// Deletes our table, if there is one.
pub fn fw_nftables_del_table(nfnl: &Netlink, family: i32) -> Result {
    check_family(family)?;
    let m = Message::new_nft_table(nfnl, false, family, &NFT_TABLE_NAME)?;
    match nfnl.nfnl_call_batch(&mut [m], NFNL_DEFAULT_TIMEOUT_USECS) {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

fn nft_set_element_modify(
    nfnl: &Netlink,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    elements: &[Element<'_>],
) -> Result {
    let m = nft_modify_elements(nfnl, add, nfproto, table, set, elements)?;
    nfnl.nfnl_call_batch(&mut [m], NFNL_DEFAULT_TIMEOUT_USECS)
}

/// The first address, and the first one after the prefix, which is 0 if there is none.
fn ip_range(source: IpAddr, prefixlen: u8) -> Result<(Vec<u8>, Vec<u8>)> {
    let (start, end) = match source {
        IpAddr::V4(a) => {
            let size = 1u64 << (32u8.saturating_sub(prefixlen));
            let start = u64::from(a.to_bits()) & !(size - 1);
            let address = |a: u64| IpAddr::from(Ipv4Addr::from_bits(a as u32));
            (address(start), address(start + size))
        }
        IpAddr::V6(_) => in_addr_prefix_range(source, prefixlen.into())?,
    };
    Ok((octets(start), octets(end)))
}

fn iprange_message(
    nfnl: &Netlink,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    source: IpAddr,
    source_prefixlen: u8,
) -> Result<Message> {
    if source_prefixlen == 0 || (source.is_ipv6() && source_prefixlen < 8) {
        return Err(Errno::EINVAL);
    }
    let (start, end) = ip_range(source, source_prefixlen)?;
    let elements: [Element<'_>; 2] = [(&start, None, 0), (&end, None, NFT_SET_ELEM_INTERVAL_END)];
    nft_modify_elements(nfnl, add, nfproto, table, set, &elements)
}

/// Adds the addresses to a set, or removes them. The set needs `flags interval`.
pub fn nft_set_element_modify_iprange(
    nfnl: &Netlink,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    source: IpAddr,
    source_prefixlen: u8,
) -> Result {
    let m = iprange_message(nfnl, add, nfproto, table, set, source, source_prefixlen)?;
    nfnl.nfnl_call_batch(&mut [m], NFNL_DEFAULT_TIMEOUT_USECS)
}

pub fn nft_set_element_modify_ip(
    nfnl: &Netlink,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    source: IpAddr,
) -> Result {
    nft_set_element_modify(
        nfnl,
        add,
        nfproto,
        table,
        set,
        &[(&octets(source), None, 0)],
    )
}

/// Adds or removes an element whose key is `element`, in the byte order that the type of the set wants, which is the
/// one of the machine for cgroups, users, groups and interfaces.
pub fn nft_set_element_modify_any(
    nfnl: &Netlink,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    element: &[u8],
) -> Result {
    nft_set_element_modify(nfnl, add, nfproto, table, set, &[(element, None, 0)])
}

/// What comes from these addresses gets the address of the interface that it leaves on.
pub fn fw_nftables_add_masquerade(
    nfnl: &Netlink,
    add: bool,
    source: IpAddr,
    source_prefixlen: u8,
) -> Result {
    if source.is_ipv6() && !socket_ipv6_is_supported() {
        return Err(Errno::EOPNOTSUPP);
    }
    let family = family_of(source);
    let modify = || {
        nft_set_element_modify_iprange(
            nfnl,
            add,
            family,
            &NFT_TABLE_NAME,
            NFT_SYSTEMD_MASQ_SET_NAME,
            source,
            source_prefixlen,
        )
    };
    match modify() {
        // There is no table yet, or somebody flushed all rules, which is not possible to prevent.
        Err(Errno::ENOENT) => {
            fw_nftables_init_family(nfnl, family)?;
            modify()
        }
        r => r,
    }
}

fn local_dnat_messages(
    nfnl: &Netlink,
    add: bool,
    protocol: i32,
    local_port: u16,
    remote: IpAddr,
    remote_port: u16,
    previous_remote: Option<IpAddr>,
) -> Result<Vec<Message>> {
    if !matches!(protocol, libc::IPPROTO_TCP | libc::IPPROTO_UDP) {
        return Err(Errno::EPROTONOSUPPORT);
    }
    if local_port == 0 || remote_port == 0 {
        return Err(Errno::EINVAL);
    }

    // Everything takes a whole register, ports the first half of it.
    let port = |p: u16| u32::from(p.to_be()).to_ne_bytes();
    let key = [protocol.to_ne_bytes(), port(local_port)].concat();
    let message = |add, remote: IpAddr| {
        let data = [&octets(remote)[..], &port(remote_port)].concat();
        let element: Element<'_> = (&key, Some(&data), 0);
        nft_modify_elements(
            nfnl,
            add,
            family_of(remote),
            &NFT_TABLE_NAME,
            &DNAT_MAP_NAME,
            &[element],
        )
    };

    let mut messages = Vec::with_capacity(2);
    if let Some(previous) = previous_remote.filter(|p| add && *p != remote) {
        messages.push(message(false, previous)?);
    }
    messages.push(message(add, remote)?);
    Ok(messages)
}

/// Forwards what is sent to a port of ours to `remote`. If that is instead of another address, this has to be given as
/// `previous_remote`.
pub fn fw_nftables_add_local_dnat(
    nfnl: &Netlink,
    add: bool,
    protocol: i32,
    local_port: u16,
    remote: IpAddr,
    remote_port: u16,
    previous_remote: Option<IpAddr>,
) -> Result {
    if remote.is_ipv6() && !socket_ipv6_is_supported() {
        return Err(Errno::EOPNOTSUPP);
    }
    let modify = |previous_remote| {
        let mut messages = local_dnat_messages(
            nfnl,
            add,
            protocol,
            local_port,
            remote,
            remote_port,
            previous_remote,
        )?;
        nfnl.nfnl_call_batch(&mut messages, NFNL_DEFAULT_TIMEOUT_USECS)
    };
    match modify(previous_remote) {
        // See fw_nftables_add_masquerade(). The previous address is gone together with the table.
        Err(Errno::ENOENT) => {
            fw_nftables_init_family(nfnl, family_of(remote))?;
            modify(None)
        }
        r => r,
    }
}

const NFPROTO_TABLE: [(i32, &str); 6] = [
    (NFPROTO_ARP, "arp"),
    (NFPROTO_BRIDGE, "bridge"),
    (NFPROTO_INET, "inet"),
    (NFPROTO_IPV4, "ip"),
    (NFPROTO_IPV6, "ip6"),
    (NFPROTO_NETDEV, "netdev"),
];

/// The family of a table, as `nft` calls it.
pub fn nfproto_to_string(nfproto: i32) -> Option<&'static str> {
    NFPROTO_TABLE
        .iter()
        .find(|(p, _)| *p == nfproto)
        .map(|(_, s)| *s)
}

pub fn nfproto_from_string(s: &str) -> Option<i32> {
    NFPROTO_TABLE.iter().find(|(_, n)| *n == s).map(|(p, _)| *p)
}

string_table! {
    /// What NFTSet= adds to a set.
    pub enum NftSetSource {
        Address = "address",
        Prefix = "prefix",
        Ifindex = "ifindex",
        Cgroup = "cgroup",
        User = "user",
        Group = "group",
    }
}

/// `NFTSetContext` is a vector of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NftSet {
    pub source: NftSetSource,
    pub nfproto: i32,
    pub table: String,
    pub set: String,
}

/// The sources that [`config_parse_nft_set`] accepts, for [`ParseContext::ltype`].
pub const NFT_SET_PARSE_NETWORK: i32 = 0;
pub const NFT_SET_PARSE_CGROUP: i32 = 1;

/// Tuples of source, protocol family, table and set.
pub fn config_parse_nft_set(c: &ParseContext<'_>, data: &mut Vec<NftSet>) -> Result<bool> {
    use NftSetSource::{Address, Cgroup, Group, Ifindex, Prefix, User};
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(true);
    }
    let bad = |what: &str, value: &str| {
        conf_log!(c, LOG_WARNING, "{what} {}, ignoring", cescape(value));
        Ok(false)
    };
    let mut p = Some(c.rvalue);
    loop {
        let tuple = match extract_first_word(
            &mut p,
            None,
            ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
        ) {
            Ok(Some(tuple)) => tuple,
            Ok(None) => return Ok(true),
            Err(e) => return c.parse_error(e),
        };
        let mut q = Some(&*tuple);
        let words =
            extract_many_words::<4>(&mut q, Some(":"), ExtractFlags::CUNESCAPE).unwrap_or_default();
        let ([Some(source_str), Some(family_str), Some(table), Some(set)], None | Some("")) =
            (words, q)
        else {
            return bad("Failed to parse NFT set", &tuple);
        };

        let accepted: &[NftSetSource] = if c.ltype == NFT_SET_PARSE_NETWORK {
            &[Address, Prefix, Ifindex]
        } else {
            &[Cgroup, User, Group]
        };
        let Some(source) = NftSetSource::from_string(&source_str).filter(|s| accepted.contains(s))
        else {
            return bad("Unknown NFT source", &source_str);
        };
        let Some(nfproto) = nfproto_from_string(&family_str) else {
            return bad("Unknown NFT protocol family", &family_str);
        };
        if !nft_identifier_valid(&table) {
            return bad("Invalid table name", &table);
        }
        if !nft_identifier_valid(&set) {
            return bad("Invalid set name", &set);
        }
        data.push(NftSet {
            source,
            nfproto,
            table,
            set,
        });
    }
}

#[cfg(test)]
#[path = "tests/firewall_util.rs"]
mod tests;
