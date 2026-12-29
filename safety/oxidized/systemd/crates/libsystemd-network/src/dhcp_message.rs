//! Messages of DHCPv4: a header, and options.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4};
use std::os::fd::BorrowedFd;

use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::hostname_util::is_localhost;
use sd_basic::in_addr_util::{in_addr_mask, in4_addr_default_prefixlen};
use sd_basic::socket_util::sendmsg_fds;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::time::Usec;
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, DispatchFlags, Value, VariantType};

use crate::dhcp_protocol::*;
use crate::dhcp_route::DhcpRoute;
use crate::dns_domain::{
    DnsLabelFlags, dns_label_escape, dns_name_from_wire_format, dns_name_is_root,
    dns_name_is_single_label, dns_name_is_valid_ldh, dns_name_normalize, dns_name_to_wire_format,
};
use crate::iovec_util::{iovec_split, iovw_merge};
use crate::ip_util::{IP_UDP_HEADER_SIZE, UDP_PAYLOAD_MAX_SIZE, udp_packet_build};
use crate::network_common::{u32_sec_to_usec, usec_to_u32_sec};
use crate::sd_dhcp_client_id::DhcpClientId;
use crate::sd_dns_resolver::{DnsResolver, dnr_parse_svc_params, dns_resolver_prio_compare};
use crate::socket_util::{ETH_P_IP, send_from, sockaddr_ll};
use crate::tlv_util::{Tlv, TlvFlags};

const DHCP_FLAG_BROADCAST: u16 = 0x8000;

/// The size of `chaddr`.
const CHADDR_SIZE: usize = 16;

/// What the first byte of the option SIP_SERVER says about the rest.
const SIP_ENCODING_DOMAINS: u8 = 0;
const SIP_ENCODING_ADDRESSES: u8 = 1;

const STRING_FLAGS: StringSafeFlags = StringSafeFlags::ALLOW_BACKSLASHES
    .union(StringSafeFlags::ALLOW_QUOTES)
    .union(StringSafeFlags::ALLOW_GLOBS);

/// `sd_dhcp_message`. Numbers are in the byte order of the host, also those of the `_be32` functions.
///
/// The functions that append an option return `EEXIST` if it is there already, except for `append_option()`, `append_option_tlv()`,
/// `append_option_addresses()`, `append_option_routes()`, `append_option_parameter_request_list()` and
/// `append_option_length_prefixed_data()`, which add to it. The functions that read one return `ENODATA` if it is missing.
#[derive(Clone, Debug)]
pub struct DhcpMessage {
    pub header: DhcpMessageHeader,
    pub options: Tlv,
}

impl Default for DhcpMessage {
    fn default() -> Self {
        Self::new()
    }
}

/// What the option 6RD contains, RFC 5969 section 7.1.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dhcp6rd {
    /// How many bits all IPv4 addresses have in common.
    pub ipv4masklen: u8,
    pub prefixlen: u8,
    pub prefix: Ipv6Addr,
    /// Of the border relays, at least one.
    pub br_addresses: Vec<Ipv4Addr>,
}

impl Dhcp6rd {
    /// How long the delegated prefix is must fit into an IPv6 address. One of length zero would be all of IPv6.
    fn is_valid(&self) -> bool {
        let delegated = 32 + u32::from(self.prefixlen);
        self.ipv4masklen <= 32 && (1..=128).contains(&(delegated - u32::from(self.ipv4masklen)))
    }
}

fn octets(addresses: &[Ipv4Addr]) -> Vec<u8> {
    addresses.iter().flat_map(Ipv4Addr::octets).collect()
}

/// `EBADMSG` if there is something left.
fn addresses_from(octets: &[u8]) -> Result<Vec<Ipv4Addr>> {
    let (addresses, rest) = octets.as_chunks::<4>();
    if rest.is_empty() {
        Ok(addresses.iter().map(|a| Ipv4Addr::from(*a)).collect())
    } else {
        Err(Errno::EBADMSG)
    }
}

pub(crate) fn in4_addr_mask(address: Ipv4Addr, prefixlen: u8) -> Ipv4Addr {
    match in_addr_mask(IpAddr::V4(address), prefixlen) {
        IpAddr::V4(a) => a,
        IpAddr::V6(_) => address,
    }
}

fn in6_addr_mask(address: Ipv6Addr, prefixlen: u8) -> Ipv6Addr {
    match in_addr_mask(IpAddr::V6(address), prefixlen) {
        IpAddr::V6(a) => a,
        IpAddr::V4(_) => address,
    }
}

/// `EINVAL` for names that no other host has.
fn normalize_dns_name(name: &str) -> Result<String> {
    let normalized = dns_name_normalize(name, DnsLabelFlags::empty())?;
    if is_localhost(&normalized) || dns_name_is_root(&normalized) {
        Err(Errno::EINVAL)
    } else {
        Ok(normalized)
    }
}

/// Names one after the other, which may be compressed with pointers to earlier ones.
fn parse_domains(buf: &[u8]) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut pos = 0;
    let mut jump_barrier = 0;
    // Where to continue after the name if it has a pointer.
    let mut next_chunk = None;

    while let Some(c) = buf.get(pos) {
        pos += 1;
        match *c {
            0 => {
                let name = labels.join(".");
                if !string_is_safe(&name, StringSafeFlags::empty()) {
                    return Err(Errno::EBADMSG);
                }
                names.push(normalize_dns_name(&name)?);
                labels.clear();
                pos = next_chunk.take().unwrap_or(pos);
                jump_barrier = pos;
            }
            c @ 1..=63 => {
                let end = pos + usize::from(c);
                // There is at least the end of the name behind it.
                if end >= buf.len() {
                    return Err(Errno::EBADMSG);
                }
                labels.push(dns_label_escape(&buf[pos..end])?);
                pos = end;
            }
            c @ 0xc0.. => {
                let low = buf.get(pos).ok_or(Errno::EBADMSG)?;
                next_chunk.get_or_insert(pos + 1);
                pos = usize::from(c & !0xc0) << 8 | usize::from(*low);
                // RFC 1035, section 4.1.4: they only refer to prior occurrences.
                if pos >= jump_barrier {
                    return Err(Errno::EBADMSG);
                }
                jump_barrier = pos;
            }
            _ => return Err(Errno::EBADMSG),
        }
    }
    if labels.is_empty() && !names.is_empty() {
        Ok(names)
    } else {
        Err(Errno::EBADMSG)
    }
}

/// RFC 9463, section 5.1. `None` for one that is valid but of no use.
fn parse_dnr_one(buf: &[u8]) -> Result<Option<DnsResolver>> {
    let (priority, buf) = buf.split_first_chunk().ok_or(Errno::EBADMSG)?;
    let priority = u16::from_be_bytes(*priority);
    // RFC 9460, section 2.4.1: this is an alias, which we do not support.
    if priority == 0 {
        return Ok(None);
    }

    let (name_len, buf) = buf.split_first().ok_or(Errno::EBADMSG)?;
    let (mut name, buf) = buf
        .split_at_checked((*name_len).into())
        .ok_or(Errno::EBADMSG)?;
    let auth_name = dns_name_from_wire_format(&mut name)?;
    if auth_name.is_empty()
        || !name.is_empty()
        || !dns_name_is_valid_ldh(&auth_name)
        || dns_name_is_root(&auth_name)
    {
        return Err(Errno::EBADMSG);
    }

    // RFC 9463, section 3.1.6: there may be only a name, which we do not support.
    let Some((addrs_len, buf)) = buf.split_first() else {
        return Ok(None);
    };
    // Section 3.1.8: otherwise there is at least one address.
    if *addrs_len == 0 || addrs_len % 4 != 0 {
        return Err(Errno::EBADMSG);
    }
    let (addrs, svc_params) = buf
        .split_at_checked((*addrs_len).into())
        .ok_or(Errno::EBADMSG)?;
    let addrs = addresses_from(addrs)?;
    // Section 5.2: these have to be discarded.
    if addrs.iter().any(|a| a.is_multicast() || a.is_loopback()) {
        return Err(Errno::EBADMSG);
    }

    let mut resolver = DnsResolver {
        priority,
        auth_name: Some(auth_name),
        family: libc::AF_INET,
        addrs: addrs.into_iter().map(IpAddr::V4).collect(),
        ..Default::default()
    };
    Ok(dnr_parse_svc_params(svc_params, &mut resolver)?.then_some(resolver))
}

impl DhcpMessage {
    pub fn new() -> Self {
        Self {
            header: DhcpMessageHeader::default(),
            options: Tlv::new(TlvFlags::DHCP4),
        }
    }

    /// `EINVAL` if the address is too long for the field. For InfiniBand it is ignored.
    pub fn init_header(
        &mut self,
        op: u8,
        xid: u32,
        arp_type: u16,
        hw_addr: Option<&HwAddrData>,
    ) -> Result {
        // RFC 4390, section 2.1: the address must not be there.
        let hw_addr = hw_addr
            .filter(|_| arp_type != libc::ARPHRD_INFINIBAND)
            .map_or(&[][..], HwAddrData::bytes);
        let mut chaddr = [0; CHADDR_SIZE];
        chaddr
            .get_mut(..hw_addr.len())
            .ok_or(Errno::EINVAL)?
            .copy_from_slice(hw_addr);
        self.header = DhcpMessageHeader {
            op,
            // The field is smaller than the type.
            htype: arp_type.try_into().unwrap_or(0),
            hlen: hw_addr.len() as u8,
            xid,
            chaddr,
            magic: DHCP_MAGIC_COOKIE,
            ..Default::default()
        };
        Ok(())
    }

    pub fn set_broadcast_flag(&mut self, b: bool) {
        if b {
            self.header.flags |= DHCP_FLAG_BROADCAST;
        } else {
            self.header.flags &= !DHCP_FLAG_BROADCAST;
        }
    }

    pub fn has_broadcast_flag(&self) -> bool {
        self.header.flags & DHCP_FLAG_BROADCAST != 0
    }

    pub fn get_hw_addr(&self) -> Result<HwAddrData> {
        let chaddr = self
            .header
            .chaddr
            .get(..self.header.hlen.into())
            .ok_or(Errno::EBADMSG)?;
        HwAddrData::new(chaddr)
    }

    pub fn has_option(&self, code: u8) -> bool {
        self.options.contains(code.into())
    }

    pub fn remove_option(&mut self, code: u8) {
        self.options.remove(code.into());
    }

    fn refuse_existing(&self, code: u8) -> Result {
        if self.has_option(code) {
            Err(Errno::EEXIST)
        } else {
            Ok(())
        }
    }

    pub fn append_option(&mut self, code: u8, data: &[u8]) -> Result {
        self.options.append(code.into(), data)
    }

    pub fn append_option_tlv(&mut self, tlv: &Tlv) -> Result {
        self.options.append_tlv(tlv)
    }

    pub fn append_option_flag(&mut self, code: u8) -> Result {
        self.refuse_existing(code)?;
        self.append_option(code, &[])
    }

    pub fn append_option_u8(&mut self, code: u8, data: u8) -> Result {
        self.refuse_existing(code)?;
        self.append_option(code, &[data])
    }

    pub fn append_option_u16(&mut self, code: u8, data: u16) -> Result {
        self.refuse_existing(code)?;
        self.append_option(code, &data.to_be_bytes())
    }

    pub fn append_option_be32(&mut self, code: u8, data: u32) -> Result {
        self.refuse_existing(code)?;
        self.append_option(code, &data.to_be_bytes())
    }

    pub fn append_option_sec(&mut self, code: u8, usec: Usec) -> Result {
        self.append_option_be32(code, usec_to_u32_sec(usec))
    }

    pub fn append_option_address(&mut self, code: u8, addr: Ipv4Addr) -> Result {
        self.append_option_be32(code, addr.into())
    }

    /// Does nothing without addresses. SIP_SERVER must not be there.
    pub fn append_option_addresses(&mut self, code: u8, addrs: &[Ipv4Addr]) -> Result {
        if addrs.is_empty() {
            return Ok(());
        }
        let mut buf = octets(addrs);
        if code == SD_DHCP_OPTION_SIP_SERVER {
            self.refuse_existing(code)?;
            buf.insert(0, SIP_ENCODING_ADDRESSES);
        }
        self.append_option(code, &buf)
    }

    /// Does nothing for an empty string.
    pub fn append_option_string(&mut self, code: u8, data: &str) -> Result {
        if data.is_empty() {
            return Ok(());
        }
        if !string_is_safe(data, STRING_FLAGS) {
            return Err(Errno::EINVAL);
        }
        self.refuse_existing(code)?;
        self.append_option(code, data.as_bytes())
    }

    /// `EINVAL` if the length of a prefix is not that of its class.
    fn append_option_static_routes(&mut self, routes: &[DhcpRoute]) -> Result {
        let mut addrs = Vec::with_capacity(2 * routes.len());
        for route in routes {
            let prefixlen = in4_addr_default_prefixlen(route.dst_addr)?;
            if prefixlen != route.dst_prefixlen {
                return Err(Errno::EINVAL);
            }
            addrs.extend([in4_addr_mask(route.dst_addr, prefixlen), route.gw_addr]);
        }
        self.append_option_addresses(SD_DHCP_OPTION_STATIC_ROUTE, &addrs)
    }

    fn append_option_classless_static_routes(&mut self, code: u8, routes: &[DhcpRoute]) -> Result {
        if routes.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::new();
        for route in routes {
            if route.dst_prefixlen > 32 {
                return Err(Errno::EINVAL);
            }
            buf.push(route.dst_prefixlen);
            let dst = in4_addr_mask(route.dst_addr, route.dst_prefixlen).octets();
            buf.extend(dst.iter().take(route.dst_prefixlen.div_ceil(8).into()));
            buf.extend(route.gw_addr.octets());
        }
        self.append_option(code, &buf)
    }

    /// `EINVAL` if the option is not one for routes.
    pub fn append_option_routes(&mut self, code: u8, routes: &[DhcpRoute]) -> Result {
        match code {
            SD_DHCP_OPTION_STATIC_ROUTE => self.append_option_static_routes(routes),
            SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE
            | SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE => {
                self.append_option_classless_static_routes(code, routes)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    pub fn append_option_6rd(&mut self, sixrd: &Dhcp6rd) -> Result {
        self.refuse_existing(SD_DHCP_OPTION_6RD)?;
        if !sixrd.is_valid() || sixrd.br_addresses.is_empty() {
            return Err(Errno::EINVAL);
        }
        let mut buf = vec![sixrd.ipv4masklen, sixrd.prefixlen];
        buf.extend(in6_addr_mask(sixrd.prefix, sixrd.prefixlen).octets());
        buf.extend(octets(&sixrd.br_addresses));
        self.append_option(SD_DHCP_OPTION_6RD, &buf)
    }

    pub fn append_option_client_id(&mut self, id: &DhcpClientId) -> Result {
        let raw = id.get_raw()?;
        self.refuse_existing(SD_DHCP_OPTION_CLIENT_IDENTIFIER)?;
        self.append_option(SD_DHCP_OPTION_CLIENT_IDENTIFIER, raw)
    }

    pub fn append_option_parameter_request_list(&mut self, prl: &BTreeSet<u8>) -> Result {
        if prl.is_empty() {
            return Ok(());
        }
        self.append_option(
            SD_DHCP_OPTION_PARAMETER_REQUEST_LIST,
            &prl.iter().copied().collect::<Vec<u8>>(),
        )
    }

    fn append_option_fqdn(&mut self, flags: u8, is_client: bool, fqdn: &str) -> Result {
        // RFC 4702, section 2.2: the two bytes after the flags are deprecated, and have to be this.
        let rcode = if is_client { 0 } else { 255 };
        // Section 2.1: the flag E is for the encoding of DNS. A server has to ignore names of clients without it, as it has to use
        // the encoding of the client.
        let mut buf = vec![flags | DHCP_FQDN_FLAG_E, rcode, rcode];
        buf.extend(dns_name_to_wire_format(fqdn, DHCP_MAX_FQDN_LENGTH, false)?);
        self.append_option(SD_DHCP_OPTION_FQDN, &buf)
    }

    /// As HOST_NAME if it is a single label, otherwise as FQDN with the flags. A client must not send both, RFC 4702 section 3.1.
    pub fn append_option_hostname(&mut self, flags: u8, is_client: bool, hostname: &str) -> Result {
        if hostname.is_empty() {
            return Ok(());
        }
        self.refuse_existing(SD_DHCP_OPTION_HOST_NAME)?;
        self.refuse_existing(SD_DHCP_OPTION_FQDN)?;
        if dns_name_is_single_label(hostname) {
            self.append_option_string(SD_DHCP_OPTION_HOST_NAME, hostname)
        } else {
            self.append_option_fqdn(flags, is_client, hostname)
        }
    }

    pub fn append_option_sub_tlv(&mut self, code: u8, tlv: &Tlv) -> Result {
        if tlv.is_empty() {
            return Ok(());
        }
        self.refuse_existing(code)?;
        self.append_option(code, &tlv.build()?)
    }

    pub fn append_option_length_prefixed_data<T: AsRef<[u8]>>(
        &mut self,
        code: u8,
        length_size: usize,
        entries: &[T],
    ) -> Result {
        let buf = iovw_merge(entries, length_size)?;
        if buf.is_empty() {
            Ok(())
        } else {
            self.append_option(code, &buf)
        }
    }

    /// The first part of the option that has the length.
    pub fn get_option(&self, code: u8, length: usize) -> Result<&[u8]> {
        self.options.get_full(code.into(), length)
    }

    fn get_option_array<const N: usize>(&self, code: u8) -> Result<[u8; N]> {
        self.get_option(code, N)?
            .try_into()
            .ok()
            .ok_or(Errno::ENODATA)
    }

    /// All parts of the option.
    pub fn get_option_alloc(&self, code: u8) -> Result<Vec<u8>> {
        self.options.get_alloc(code.into())
    }

    pub fn get_option_flag(&self, code: u8) -> Result {
        self.get_option(code, 0).map(drop)
    }

    pub fn get_option_u8(&self, code: u8) -> Result<u8> {
        self.get_option_array(code).map(u8::from_be_bytes)
    }

    pub fn get_option_u16(&self, code: u8) -> Result<u16> {
        self.get_option_array(code).map(u16::from_be_bytes)
    }

    pub fn get_option_be32(&self, code: u8) -> Result<u32> {
        self.get_option_array(code).map(u32::from_be_bytes)
    }

    pub fn get_option_sec(&self, code: u8, max_as_infinity: bool) -> Result<Usec> {
        self.get_option_be32(code)
            .map(|s| u32_sec_to_usec(s, max_as_infinity))
    }

    pub fn get_option_address(&self, code: u8) -> Result<Ipv4Addr> {
        self.get_option_be32(code).map(Ipv4Addr::from)
    }

    /// At least one. `ENODATA` as well if SIP_SERVER has names instead.
    pub fn get_option_addresses(&self, code: u8) -> Result<Vec<Ipv4Addr>> {
        let buf = self.get_option_alloc(code)?;
        let mut octets = buf.as_slice();
        if code == SD_DHCP_OPTION_SIP_SERVER {
            let (encoding, rest) = octets.split_first().ok_or(Errno::EBADMSG)?;
            if *encoding != SIP_ENCODING_ADDRESSES {
                return Err(Errno::ENODATA);
            }
            octets = rest;
        }
        let addrs = addresses_from(octets)?;
        if addrs.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(addrs)
        }
    }

    /// Not empty, and valid text.
    pub fn get_option_string(&self, code: u8) -> Result<String> {
        let mut buf = self.get_option_alloc(code)?;
        if buf.is_empty() {
            return Err(Errno::ENODATA);
        }
        // Some servers have one at the end.
        if buf.last() == Some(&0) {
            buf.pop();
        }
        if buf.contains(&0) {
            return Err(Errno::EBADMSG);
        }
        if buf.is_empty() {
            return Err(Errno::ENODATA);
        }
        String::from_utf8(buf)
            .ok()
            .filter(|s| string_is_safe(s, STRING_FLAGS))
            .ok_or(Errno::EBADMSG)
    }

    fn get_option_static_routes(&self) -> Result<Vec<DhcpRoute>> {
        let addrs = self.get_option_addresses(SD_DHCP_OPTION_STATIC_ROUTE)?;
        let (pairs, rest) = addrs.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(Errno::EBADMSG);
        }
        let mut routes = Vec::new();
        for [dst, gw_addr] in pairs {
            let Ok(dst_prefixlen) = in4_addr_default_prefixlen(*dst) else {
                continue;
            };
            let dst_addr = in4_addr_mask(*dst, dst_prefixlen);
            // RFC 2132, section 5.8: the default route is not allowed here.
            if !dst_addr.is_unspecified() {
                routes.push(DhcpRoute {
                    dst_addr,
                    gw_addr: *gw_addr,
                    dst_prefixlen,
                });
            }
        }
        if routes.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(routes)
        }
    }

    fn get_option_classless_static_routes(&self, code: u8) -> Result<Vec<DhcpRoute>> {
        let buf = self.get_option_alloc(code)?;
        let mut rest = buf.as_slice();
        let mut routes = Vec::new();
        while let Some((&dst_prefixlen, r)) = rest.split_first() {
            if dst_prefixlen > 32 {
                return Err(Errno::EBADMSG);
            }
            let (prefix, r) = r
                .split_at_checked(dst_prefixlen.div_ceil(8).into())
                .ok_or(Errno::EBADMSG)?;
            let (gw, r) = r.split_first_chunk::<4>().ok_or(Errno::EBADMSG)?;
            let mut dst = [0; 4];
            dst.iter_mut().zip(prefix).for_each(|(d, p)| *d = *p);
            routes.push(DhcpRoute {
                dst_addr: in4_addr_mask(dst.into(), dst_prefixlen),
                gw_addr: (*gw).into(),
                dst_prefixlen,
            });
            rest = r;
        }
        if routes.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(routes)
        }
    }

    /// At least one. `EINVAL` if the option is not one for routes.
    pub fn get_option_routes(&self, code: u8) -> Result<Vec<DhcpRoute>> {
        match code {
            SD_DHCP_OPTION_STATIC_ROUTE => self.get_option_static_routes(),
            SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE
            | SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE => {
                self.get_option_classless_static_routes(code)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    pub fn get_option_6rd(&self) -> Result<Dhcp6rd> {
        let buf = self.get_option_alloc(SD_DHCP_OPTION_6RD)?;
        let Some(([ipv4masklen, prefixlen], rest)) = buf.split_first_chunk() else {
            return Err(Errno::EBADMSG);
        };
        let (prefix, br_addresses) = rest.split_first_chunk::<16>().ok_or(Errno::EBADMSG)?;
        let sixrd = Dhcp6rd {
            ipv4masklen: *ipv4masklen,
            prefixlen: *prefixlen,
            // The receiver has to ignore the other bits.
            prefix: in6_addr_mask((*prefix).into(), *prefixlen),
            br_addresses: addresses_from(br_addresses)?,
        };
        if sixrd.is_valid() && !sixrd.br_addresses.is_empty() {
            Ok(sixrd)
        } else {
            Err(Errno::EBADMSG)
        }
    }

    pub fn get_option_client_id(&self) -> Result<DhcpClientId> {
        let mut id = DhcpClientId::default();
        id.set_raw(&self.get_option_alloc(SD_DHCP_OPTION_CLIENT_IDENTIFIER)?)?;
        Ok(id)
    }

    pub fn get_option_parameter_request_list(&self) -> Result<BTreeSet<u8>> {
        let prl = self.get_option_alloc(SD_DHCP_OPTION_PARAMETER_REQUEST_LIST)?;
        if prl.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(prl.into_iter().collect())
        }
    }

    /// The flags and the name. `EOPNOTSUPP` if it is not in the encoding of DNS.
    pub fn get_option_fqdn(&self) -> Result<(u8, String)> {
        let buf = self.get_option_alloc(SD_DHCP_OPTION_FQDN)?;
        let Some(([flags, _, _], mut name)) = buf.split_first_chunk() else {
            return Err(Errno::EBADMSG);
        };
        if name.is_empty() {
            return Err(Errno::EBADMSG);
        }
        if flags & DHCP_FQDN_FLAG_E == 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        let fqdn = dns_name_from_wire_format(&mut name)?;
        if !name.is_empty() {
            return Err(Errno::EBADMSG);
        }
        if fqdn.is_empty() {
            return Err(Errno::ENODATA);
        }
        if !string_is_safe(&fqdn, StringSafeFlags::empty()) {
            return Err(Errno::EBADMSG);
        }
        Ok((*flags, normalize_dns_name(&fqdn)?))
    }

    /// For HOST_NAME and DOMAIN_NAME.
    pub fn get_option_dns_name(&self, code: u8) -> Result<String> {
        normalize_dns_name(&self.get_option_string(code)?)
    }

    /// From FQDN if that is there and valid, or else from HOST_NAME.
    pub fn get_option_hostname(&self) -> Result<String> {
        self.get_option_fqdn()
            .map(|(_, fqdn)| fqdn)
            .or_else(|_| self.get_option_dns_name(SD_DHCP_OPTION_HOST_NAME))
    }

    /// For DOMAIN_SEARCH and SIP_SERVER, at least one. `ENODATA` as well if the latter has addresses instead.
    pub fn get_option_domains(&self, code: u8) -> Result<Vec<String>> {
        let buf = self.get_option_alloc(code)?;
        if code != SD_DHCP_OPTION_SIP_SERVER {
            return parse_domains(&buf);
        }
        match buf.split_first() {
            Some((&SIP_ENCODING_DOMAINS, names)) => parse_domains(names),
            Some(_) => Err(Errno::ENODATA),
            None => Err(Errno::EBADMSG),
        }
    }

    /// Not empty.
    pub fn get_option_sub_tlv(&self, code: u8, flags: TlvFlags) -> Result<Tlv> {
        let mut tlv = Tlv::new(flags);
        tlv.parse(&self.get_option_alloc(code)?)?;
        if tlv.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(tlv)
        }
    }

    /// At least one entry.
    pub fn get_option_length_prefixed_data(
        &self,
        code: u8,
        length_size: usize,
    ) -> Result<Vec<Vec<u8>>> {
        let entries = iovec_split(&self.get_option_alloc(code)?, length_size)?;
        if entries.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(entries)
        }
    }

    /// Those that are of use, sorted by their priority. At least one.
    pub fn get_option_dnr(&self) -> Result<Vec<DnsResolver>> {
        let mut resolvers = Vec::new();
        for entry in self.get_option_length_prefixed_data(SD_DHCP_OPTION_V4_DNR, 2)? {
            resolvers.extend(parse_dnr_one(&entry)?);
        }
        resolvers.sort_by(dns_resolver_prio_compare);
        if resolvers.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(resolvers)
        }
    }

    /// `EBADMSG` for what is no message, or not the one expected. An `op` of 0 accepts requests and replies, an `arp_type` that is
    /// larger than a byte any type.
    pub fn parse(
        buf: &[u8],
        op: u8,
        xid: Option<u32>,
        arp_type: u16,
        hw_addr: Option<&HwAddrData>,
    ) -> Result<DhcpMessage> {
        let (header, options) = buf.split_first_chunk().ok_or(Errno::EBADMSG)?;
        // What does not fit into a packet cannot come from one, and could not be sent again.
        if buf.len() > UDP_PAYLOAD_MAX_SIZE {
            return Err(Errno::EBADMSG);
        }
        let header = DhcpMessageHeader::from_bytes(header);
        if !matches!(header.op, BOOTREQUEST | BOOTREPLY)
            || (op != 0 && header.op != op)
            || xid.is_some_and(|xid| header.xid != xid)
            || u8::try_from(arp_type).is_ok_and(|t| header.htype != t)
        {
            return Err(Errno::EBADMSG);
        }
        let chaddr = header
            .chaddr
            .get(..header.hlen.into())
            .ok_or(Errno::EBADMSG)?;
        if hw_addr.is_some_and(|a| a.bytes() != chaddr) {
            return Err(Errno::EBADMSG);
        }

        let mut message = DhcpMessage {
            header,
            options: Tlv::new(TlvFlags::DHCP4),
        };
        // BOOTP, which has no options.
        if message.header.magic != DHCP_MAGIC_COOKIE {
            return Ok(message);
        }
        message.options.parse(options)?;

        // Fields that continue the options are cleared. Otherwise these would be sent, and parsed, twice.
        let overload = message
            .get_option_u8(SD_DHCP_OPTION_OVERLOAD)
            .unwrap_or(DHCP_OVERLOAD_NONE);
        if overload & DHCP_OVERLOAD_FILE != 0 {
            message.options.parse(&message.header.file)?;
            message.header.file.fill(0);
        }
        if overload & DHCP_OVERLOAD_SNAME != 0 {
            message.options.parse(&message.header.sname)?;
            message.header.sname.fill(0);
        }
        Ok(message)
    }

    fn unpadded_size(&self) -> usize {
        DHCP_MESSAGE_HEADER_SIZE + self.options.size()
    }

    /// How long the result of `build()` is.
    pub fn payload_size(&self) -> usize {
        self.unpadded_size().max(BOOTP_MESSAGE_SIZE)
    }

    /// With the headers of IP and UDP.
    pub fn packet_size(&self) -> usize {
        IP_UDP_HEADER_SIZE + self.payload_size()
    }

    /// `E2BIG` if it does not fit into a packet.
    pub fn build(&self) -> Result<Vec<u8>> {
        if self.unpadded_size() > UDP_PAYLOAD_MAX_SIZE {
            return Err(Errno::E2BIG);
        }
        let mut buf = self.header.to_bytes();
        buf.extend(self.options.build()?);
        // Some implementations refuse messages that are shorter than those of BOOTP.
        buf.resize(buf.len().max(BOOTP_MESSAGE_SIZE), 0);
        Ok(buf)
    }

    pub fn build_json(&self) -> Value {
        let h = &self.header;
        let overload = self
            .get_option_u8(SD_DHCP_OPTION_OVERLOAD)
            .unwrap_or(DHCP_OVERLOAD_NONE);
        // Fields that contain only zeroes, or options, are left out.
        let field = |flag: u8, data: &[u8]| {
            let used = overload & flag == 0 && data.iter().any(|b| *b != 0);
            if used { json::hex(data) } else { Value::NULL }
        };
        json::Builder::new()
            .unsigned("op", h.op)
            .unsigned("htype", h.htype)
            .unsigned("hops", h.hops)
            .unsigned("xid", h.xid)
            .unsigned("secs", h.secs)
            .unsigned("flags", h.flags)
            .hex("ciaddr", &h.ciaddr.octets())
            .hex("yiaddr", &h.yiaddr.octets())
            .hex("siaddr", &h.siaddr.octets())
            .hex("giaddr", &h.giaddr.octets())
            .hex_non_empty("chaddr", h.chaddr.get(..h.hlen.into()).unwrap_or(&h.chaddr))
            .non_null("sname", field(DHCP_OVERLOAD_SNAME, &h.sname))
            .non_null("file", field(DHCP_OVERLOAD_FILE, &h.file))
            .non_null("options", self.options.build_json())
            .build()
    }

    pub fn parse_json(v: &Value) -> Result<DhcpMessage> {
        #[derive(Default)]
        struct Param {
            op: u8,
            htype: u8,
            hops: u8,
            xid: u32,
            secs: u16,
            flags: u16,
            ciaddr: Vec<u8>,
            yiaddr: Vec<u8>,
            siaddr: Vec<u8>,
            giaddr: Vec<u8>,
            chaddr: Vec<u8>,
            sname: Vec<u8>,
            file: Vec<u8>,
            options: Option<Tlv>,
        }
        fn dispatch_options(
            _name: &str,
            v: &Value,
            _flags: DispatchFlags,
            options: &mut Option<Tlv>,
        ) -> Result {
            options.insert(Tlv::new(TlvFlags::DHCP4)).parse_json(v)
        }
        static TABLE: &[json::DispatchField<Param>] = sd_varlink::dispatch_table! { Param;
            "op",      _,                   json::dispatch_uint8,  op,      json::MANDATORY;
            "htype",   _,                   json::dispatch_uint8,  htype,   0;
            "hops",    _,                   json::dispatch_uint8,  hops,    0;
            "xid",     _,                   json::dispatch_uint32, xid,     0;
            "secs",    _,                   json::dispatch_uint16, secs,    0;
            "flags",   _,                   json::dispatch_uint16, flags,   0;
            "ciaddr",  VariantType::String, json::dispatch_unhex,  ciaddr,  0;
            "yiaddr",  VariantType::String, json::dispatch_unhex,  yiaddr,  0;
            "siaddr",  VariantType::String, json::dispatch_unhex,  siaddr,  0;
            "giaddr",  VariantType::String, json::dispatch_unhex,  giaddr,  0;
            "chaddr",  VariantType::String, json::dispatch_unhex,  chaddr,  0;
            "sname",   VariantType::String, json::dispatch_unhex,  sname,   0;
            "file",    VariantType::String, json::dispatch_unhex,  file,    0;
            "options", VariantType::Array,  dispatch_options,      options, 0;
        };
        fn address(octets: &[u8]) -> Result<Ipv4Addr> {
            match octets {
                [] => Ok(Ipv4Addr::UNSPECIFIED),
                _ => <[u8; 4]>::try_from(octets)
                    .map(Ipv4Addr::from)
                    .ok()
                    .ok_or(Errno::EINVAL),
            }
        }
        fn field<const N: usize>(data: &[u8]) -> Result<[u8; N]> {
            let mut field = [0; N];
            field
                .get_mut(..data.len())
                .ok_or(Errno::EINVAL)?
                .copy_from_slice(data);
            Ok(field)
        }

        let mut p = Param::default();
        json::dispatch(v, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p)?;
        if !matches!(p.op, BOOTREQUEST | BOOTREPLY) {
            return Err(Errno::EINVAL);
        }
        let header = DhcpMessageHeader {
            op: p.op,
            htype: p.htype,
            hlen: p.chaddr.len().try_into().ok().ok_or(Errno::EINVAL)?,
            hops: p.hops,
            xid: p.xid,
            secs: p.secs,
            flags: p.flags,
            ciaddr: address(&p.ciaddr)?,
            yiaddr: address(&p.yiaddr)?,
            siaddr: address(&p.siaddr)?,
            giaddr: address(&p.giaddr)?,
            chaddr: field(&p.chaddr)?,
            sname: field(&p.sname)?,
            file: field(&p.file)?,
            magic: DHCP_MAGIC_COOKIE,
        };
        Ok(DhcpMessage {
            header,
            options: p.options.unwrap_or_else(|| Tlv::new(TlvFlags::DHCP4)),
        })
    }

    /// From the address `src_addr` unless that is 0.0.0.0.
    pub fn send_udp(
        &self,
        fd: BorrowedFd<'_>,
        src_addr: Ipv4Addr,
        dst_addr: Ipv4Addr,
        dst_port: u16,
    ) -> Result {
        send_from(
            fd,
            &self.build()?,
            src_addr,
            SocketAddrV4::new(dst_addr, dst_port),
        )
    }

    /// With a packet socket. For `ip_service_type` see [`udp_packet_build`].
    #[allow(clippy::too_many_arguments)]
    pub fn send_raw(
        &self,
        fd: BorrowedFd<'_>,
        ifindex: i32,
        src_addr: Ipv4Addr,
        src_port: u16,
        dst_hw_addr: &HwAddrData,
        dst_addr: Ipv4Addr,
        dst_port: u16,
        ip_service_type: i32,
    ) -> Result {
        let payload = self.build()?;
        let headers = udp_packet_build(
            src_addr,
            src_port,
            dst_addr,
            dst_port,
            ip_service_type,
            &[&payload],
        )?;
        let link = sockaddr_ll(ETH_P_IP, ifindex, 0, dst_hw_addr.bytes());
        sendmsg_fds(fd, &[&headers, &payload], &[], Some(&link), 0).map(drop)
    }
}
