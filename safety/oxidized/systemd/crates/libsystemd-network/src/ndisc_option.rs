//! The options of the messages of neighbor discovery. Lifetimes are relative to when the message was received or is sent, `*_until` are
//! times on `CLOCK_BOOTTIME`, from which the lifetime is calculated when a message is sent.

use std::cmp::Ordering;
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::BorrowedFd;

use sd_basic::ether_addr_util::{EtherAddr, ether_addr_is_null};
use sd_basic::hostname_util::is_localhost;
use sd_basic::in_addr_util::{in_addr_mask, in6_addr_is_link_local};
use sd_basic::string_util::{URI_RESERVED, URI_UNRESERVED, in_charset};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, usec_sub_unsigned};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use crate::dns_domain::{
    DNS_LABEL_MAX, DnsLabelFlags, dns_label_escape, dns_name_from_wire_format, dns_name_is_root,
    dns_name_is_valid_ldh, dns_name_normalize, dns_name_to_wire_format,
};
use crate::icmp6_packet::Icmp6Packet;
use crate::icmp6_util::icmp6_send;
use crate::network_common::{u16_sec_to_usec, u32_sec_to_usec, usec_to_u16_sec, usec_to_u32_sec};
use crate::sd_dns_resolver::{
    DNS_SVC_PARAM_KEY_ALPN, DNS_SVC_PARAM_KEY_DOHPATH, DNS_SVC_PARAM_KEY_PORT, DnsResolver,
    dnr_parse_svc_params, dns_resolver_transports_to_strv,
};
use crate::sd_ndisc_protocol::*;

/// RFCs do not limit the number, but typically there are only a few.
const MAX_OPTIONS: usize = 128;

const IPV6_MIN_MTU: u32 = 1280;

const PREF64_SCALED_LIFETIME_MASK: u16 = 0xfff8;
const PREF64_PLC_MASK: u16 = 0x0007;
pub const PREF64_MAX_LIFETIME_USEC: Usec = 65528 * USEC_PER_SEC;

/// `struct ip6_hdr`
pub type Ip6Header = [u8; 40];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NDiscPrefix {
    pub flags: u8,
    pub prefixlen: u8,
    pub address: Ipv6Addr,
    pub valid_lifetime: Usec,
    pub preferred_lifetime: Usec,
    pub valid_until: Usec,
    pub preferred_until: Usec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NDiscHomeAgent {
    pub preference: u16,
    pub lifetime: Usec,
    pub valid_until: Usec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NDiscRoute {
    pub preference: u8,
    pub prefixlen: u8,
    pub address: Ipv6Addr,
    pub lifetime: Usec,
    pub valid_until: Usec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NDiscRdnss {
    pub addresses: Vec<Ipv6Addr>,
    pub lifetime: Usec,
    pub valid_until: Usec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NDiscDnssl {
    pub domains: Vec<String>,
    pub lifetime: Usec,
    pub valid_until: Usec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NDiscPrefix64 {
    pub prefixlen: u8,
    pub prefix: Ipv6Addr,
    pub lifetime: Usec,
    pub valid_until: Usec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NDiscDnr {
    pub resolver: DnsResolver,
    pub lifetime: Usec,
    pub valid_until: Usec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NDiscOption {
    SourceLinkLayerAddress(EtherAddr),
    TargetLinkLayerAddress(EtherAddr),
    Prefix(NDiscPrefix),
    RedirectedHeader(Ip6Header),
    Mtu(u32),
    HomeAgent(NDiscHomeAgent),
    Route(NDiscRoute),
    Rdnss(NDiscRdnss),
    FlagsExtension(u64),
    Dnssl(NDiscDnssl),
    CaptivePortal(String),
    Prefix64(NDiscPrefix64),
    EncryptedDns(NDiscDnr),
    /// Only the type of what is not parsed.
    Unsupported(u8),
}

fn in6_addr_mask(addr: Ipv6Addr, prefixlen: u8) -> Ipv6Addr {
    match in_addr_mask(IpAddr::V6(addr), prefixlen) {
        IpAddr::V6(a) => a,
        IpAddr::V4(_) => addr,
    }
}

/// What is left at `timestamp`.
fn remaining(lifetime: Usec, valid_until: Usec, timestamp: Usec) -> Usec {
    lifetime.min(usec_sub_unsigned(valid_until, timestamp))
}

/// Type and length, the latter is filled in by [`finish`].
fn header(option_type: u8) -> Vec<u8> {
    vec![option_type, 0]
}

/// Pads with zeroes and sets the length, in units of 8 bytes. What is beyond the largest length that can be written is lost.
fn finish(mut buf: Vec<u8>) -> Vec<u8> {
    buf.resize(buf.len().next_multiple_of(8), 0);
    let len = (buf.len() / 8) as u8;
    buf[1] = len;
    buf.truncate(usize::from(len) * 8);
    buf
}

const PREFIX_LENGTH_CODE_TO_PREFIX_LENGTH: [u8; 6] = [96, 64, 56, 48, 40, 32];

/// The code for the length of a NAT64 prefix. `EINVAL` if there is none.
pub fn pref64_prefix_length_to_plc(prefixlen: u8) -> Result<u8> {
    let code = PREFIX_LENGTH_CODE_TO_PREFIX_LENGTH
        .iter()
        .position(|l| *l == prefixlen);
    code.map(|c| c as u8).ok_or(Errno::EINVAL)
}

fn pref64_lifetime_and_plc_parse(lifetime_and_plc: u16) -> Result<(u8, Usec)> {
    let plc = usize::from(lifetime_and_plc & PREF64_PLC_MASK);
    let prefixlen = *PREFIX_LENGTH_CODE_TO_PREFIX_LENGTH
        .get(plc)
        .ok_or(Errno::EINVAL)?;
    Ok((
        prefixlen,
        Usec::from(lifetime_and_plc & PREF64_SCALED_LIFETIME_MASK) * USEC_PER_SEC,
    ))
}

impl NDiscOption {
    pub fn option_type(&self) -> u8 {
        match self {
            Self::SourceLinkLayerAddress(_) => SD_NDISC_OPTION_SOURCE_LL_ADDRESS,
            Self::TargetLinkLayerAddress(_) => SD_NDISC_OPTION_TARGET_LL_ADDRESS,
            Self::Prefix(_) => SD_NDISC_OPTION_PREFIX_INFORMATION,
            Self::RedirectedHeader(_) => SD_NDISC_OPTION_REDIRECTED_HEADER,
            Self::Mtu(_) => SD_NDISC_OPTION_MTU,
            Self::HomeAgent(_) => SD_NDISC_OPTION_HOME_AGENT,
            Self::Route(_) => SD_NDISC_OPTION_ROUTE_INFORMATION,
            Self::Rdnss(_) => SD_NDISC_OPTION_RDNSS,
            Self::FlagsExtension(_) => SD_NDISC_OPTION_FLAGS_EXTENSION,
            Self::Dnssl(_) => SD_NDISC_OPTION_DNSSL,
            Self::CaptivePortal(_) => SD_NDISC_OPTION_CAPTIVE_PORTAL,
            Self::Prefix64(_) => SD_NDISC_OPTION_PREF64,
            Self::EncryptedDns(_) => SD_NDISC_OPTION_ENCRYPTED_DNS,
            Self::Unsupported(t) => *t,
        }
    }

    /// In which order options are sent. What does not differ here is sent in the order it was added.
    fn compare_func(&self, other: &Self) -> Ordering {
        let network = |o: &Self| match o {
            Self::Prefix(p) => Some((p.prefixlen, p.address)),
            Self::Route(r) => Some((r.prefixlen, r.address)),
            Self::Prefix64(p) => Some((p.prefixlen, p.prefix)),
            _ => None,
        };
        self.option_type()
            .cmp(&other.option_type())
            .then_with(|| network(self).cmp(&network(other)))
    }

    /// Whether only one of the two can be in a message.
    fn conflicts(&self, other: &Self) -> bool {
        let multiple = matches!(
            self,
            Self::Rdnss(_) | Self::Dnssl(_) | Self::EncryptedDns(_) | Self::Unsupported(_)
        );
        !multiple && self.compare_func(other).is_eq()
    }

    /// Without the ones that cannot be sent, for which there is `None`.
    fn build(&self, timestamp: Usec) -> Option<Result<Vec<u8>>> {
        let mut buf = header(self.option_type());
        match self {
            Self::SourceLinkLayerAddress(mac) | Self::TargetLinkLayerAddress(mac) => {
                buf.extend(mac)
            }
            Self::Prefix(p) => {
                let valid = remaining(p.valid_lifetime, p.valid_until, timestamp);
                let pref = valid.min(remaining(
                    p.preferred_lifetime,
                    p.preferred_until,
                    timestamp,
                ));
                buf.extend([p.prefixlen, p.flags]);
                buf.extend(usec_to_u32_sec(valid).to_be_bytes());
                buf.extend(usec_to_u32_sec(pref).to_be_bytes());
                buf.extend([0; 4]);
                buf.extend(p.address.octets());
            }
            Self::RedirectedHeader(hdr) => {
                buf.extend([0; 6]);
                buf.extend(hdr);
            }
            Self::Mtu(mtu) => {
                buf.extend([0; 2]);
                buf.extend(mtu.to_be_bytes());
            }
            Self::HomeAgent(h) => {
                buf.extend([0; 2]);
                buf.extend(h.preference.to_be_bytes());
                buf.extend(
                    usec_to_u16_sec(remaining(h.lifetime, h.valid_until, timestamp)).to_be_bytes(),
                );
            }
            Self::Route(r) => {
                buf.extend([r.prefixlen, r.preference << 3]);
                buf.extend(
                    usec_to_u32_sec(remaining(r.lifetime, r.valid_until, timestamp)).to_be_bytes(),
                );
                buf.extend(
                    r.address
                        .octets()
                        .iter()
                        .take(usize::from(r.prefixlen.div_ceil(64)) * 8),
                );
            }
            Self::Rdnss(r) => {
                buf.extend([0; 2]);
                buf.extend(
                    usec_to_u32_sec(remaining(r.lifetime, r.valid_until, timestamp)).to_be_bytes(),
                );
                buf.extend(r.addresses.iter().flat_map(Ipv6Addr::octets));
            }
            Self::FlagsExtension(flags) => buf.extend(&flags.to_le_bytes()[1..7]),
            Self::Dnssl(d) => return Some(build_dnssl(buf, d, timestamp).map(finish)),
            Self::CaptivePortal(portal) => {
                buf.extend(portal.bytes());
                buf.push(0);
            }
            Self::Prefix64(p) => {
                let code = match pref64_prefix_length_to_plc(p.prefixlen) {
                    Ok(code) => code,
                    Err(r) => return Some(Err(r)),
                };
                let lifetime =
                    remaining(p.lifetime, p.valid_until, timestamp).div_ceil(USEC_PER_SEC) as u16;
                buf.extend(
                    (lifetime & PREF64_SCALED_LIFETIME_MASK | u16::from(code)).to_be_bytes(),
                );
                buf.extend(&p.prefix.octets()[..12]);
            }
            Self::EncryptedDns(d) => {
                return Some(build_encrypted_dns(buf, d, timestamp).map(finish));
            }
            Self::Unsupported(_) => return None,
        }
        Some(Ok(finish(buf)))
    }
}

fn build_dnssl(mut buf: Vec<u8>, dnssl: &NDiscDnssl, timestamp: Usec) -> Result<Vec<u8>> {
    buf.extend([0; 2]);
    buf.extend(
        usec_to_u32_sec(remaining(dnssl.lifetime, dnssl.valid_until, timestamp)).to_be_bytes(),
    );
    for domain in &dnssl.domains {
        buf.extend(dns_name_to_wire_format(
            domain,
            domain.len() + 2,
            /* canonical= */ false,
        )?);
    }
    // Names can be shorter than their textual form, because of escapes, but the option is not.
    buf.resize(
        8 + dnssl.domains.iter().map(|d| d.len() + 2).sum::<usize>(),
        0,
    );
    Ok(buf)
}

fn build_encrypted_dns(mut buf: Vec<u8>, dnr: &NDiscDnr, timestamp: Usec) -> Result<Vec<u8>> {
    let res = &dnr.resolver;
    let append = |buf: &mut Vec<u8>, data: &[u8]| {
        buf.extend((data.len() as u16).to_be_bytes());
        buf.extend(data);
    };
    buf.extend(res.priority.to_be_bytes());
    buf.extend(usec_to_u32_sec(remaining(dnr.lifetime, dnr.valid_until, timestamp)).to_be_bytes());

    let auth_name = res.auth_name.as_deref().unwrap_or_default();
    append(
        &mut buf,
        &dns_name_to_wire_format(auth_name, auth_name.len() + 2, /* canonical= */ false)?,
    );
    if res.addrs.is_empty() {
        // There is just the name in ADN-only mode.
        return Ok(buf);
    }

    let addrs: Vec<u8> = res
        .addrs
        .iter()
        .filter_map(|a| {
            if let IpAddr::V6(a) = a {
                Some(a.octets())
            } else {
                None
            }
        })
        .flatten()
        .collect();
    append(&mut buf, &addrs);

    // They have to be in this order.
    let mut svc_params = Vec::new();
    let mut param = |key: u16, value: &[u8]| {
        svc_params.extend(key.to_be_bytes());
        append(&mut svc_params, value);
    };
    let alpns = dns_resolver_transports_to_strv(res.transports);
    if alpns.is_empty() {
        return Err(Errno::EINVAL);
    }
    let alpns: Vec<u8> = alpns
        .iter()
        .flat_map(|alpn| std::iter::once(alpn.len() as u8).chain(alpn.bytes()))
        .collect();
    param(DNS_SVC_PARAM_KEY_ALPN, &alpns);
    if res.port > 0 {
        param(DNS_SVC_PARAM_KEY_PORT, &res.port.to_be_bytes());
    }
    if let Some(dohpath) = &res.dohpath {
        param(DNS_SVC_PARAM_KEY_DOHPATH, dohpath.as_bytes());
    }
    append(&mut buf, &svc_params);
    Ok(buf)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    offset: usize,
    option: NDiscOption,
}

/// The options of one message.
///
/// The offset that the functions named `add_*` take is where the option was found in a received packet, where conflicting ones are
/// refused with `EEXIST`. 0 is for a message to be sent, there the new option takes the place of the previous one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NDiscOptions(Vec<Entry>);

impl NDiscOptions {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &NDiscOption> {
        self.0.iter().map(|e| &e.option)
    }

    /// The nth option, with its offset.
    pub(crate) fn get(&self, index: usize) -> Option<(usize, &NDiscOption)> {
        self.0.get(index).map(|e| (e.offset, &e.option))
    }

    /// For types that can be there only once.
    pub fn get_by_type(&self, option_type: u8) -> Option<&NDiscOption> {
        self.iter().find(|o| o.option_type() == option_type)
    }

    pub fn get_mac(&self, option_type: u8) -> Result<EtherAddr> {
        match self.get_by_type(option_type) {
            Some(
                NDiscOption::SourceLinkLayerAddress(mac) | NDiscOption::TargetLinkLayerAddress(mac),
            ) => Ok(*mac),
            _ => Err(Errno::ENODATA),
        }
    }

    pub fn remove_by_type(&mut self, option_type: u8) {
        self.0.retain(|e| e.option.option_type() != option_type);
    }

    pub fn remove_prefix(&mut self, prefix: Ipv6Addr, prefixlen: u8) {
        self.0.retain(
            |e| !matches!(&e.option, NDiscOption::Prefix(p) if (p.address, p.prefixlen) == (prefix, prefixlen)),
        );
    }

    pub fn remove_route(&mut self, prefix: Ipv6Addr, prefixlen: u8) {
        self.0
            .retain(|e| !matches!(&e.option, NDiscOption::Route(r) if (r.address, r.prefixlen) == (prefix, prefixlen)));
    }

    pub fn remove_prefix64(&mut self, prefix: Ipv6Addr, prefixlen: u8) {
        self.0.retain(
            |e| !matches!(&e.option, NDiscOption::Prefix64(p) if (p.prefix, p.prefixlen) == (prefix, prefixlen)),
        );
    }

    fn replace_or_consume(&mut self, offset: usize, option: NDiscOption, max: usize) -> Result {
        if let Some(e) = self.0.iter_mut().find(|e| e.option.conflicts(&option)) {
            if offset != 0 {
                return Err(Errno::EEXIST);
            }
            e.option = option;
            return Ok(());
        }
        if self.len() >= max {
            // A code that can be told apart.
            return Err(Errno::ETOOMANYREFS);
        }
        self.0.push(Entry { offset, option });
        Ok(())
    }

    fn add(&mut self, offset: usize, option: NDiscOption) -> Result {
        self.replace_or_consume(offset, option, MAX_OPTIONS)
    }

    /// The null address removes the option.
    pub fn add_link_layer_address(
        &mut self,
        option_type: u8,
        offset: usize,
        mac: Option<EtherAddr>,
    ) -> Result {
        let Some(mac) = mac.filter(|m| !ether_addr_is_null(m)) else {
            self.remove_by_type(option_type);
            return Ok(());
        };
        let option = match option_type {
            SD_NDISC_OPTION_SOURCE_LL_ADDRESS => NDiscOption::SourceLinkLayerAddress(mac),
            SD_NDISC_OPTION_TARGET_LL_ADDRESS => NDiscOption::TargetLinkLayerAddress(mac),
            _ => return Err(Errno::EINVAL),
        };
        self.replace_or_consume(offset, option, usize::MAX)
    }

    pub fn set_link_layer_address(&mut self, option_type: u8, mac: Option<EtherAddr>) -> Result {
        self.add_link_layer_address(option_type, 0, mac)
    }

    fn parse_link_layer_address(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[option_type, _, ref mac @ ..] = opt else {
            return Err(Errno::EBADMSG);
        };
        let mac: EtherAddr = mac.try_into().ok().ok_or(Errno::EBADMSG)?;
        if ether_addr_is_null(&mac) {
            return Err(Errno::EBADMSG);
        }
        self.add_link_layer_address(option_type, offset, Some(mac))
    }

    pub fn add_prefix(&mut self, offset: usize, prefix: NDiscPrefix) -> Result {
        if prefix.prefixlen > 128 {
            return Err(Errno::EINVAL);
        }
        let address = in6_addr_mask(prefix.address, prefix.prefixlen);
        // RFC 4861 and 4862 only state that a link-local prefix should be ignored.
        if in6_addr_is_link_local(address) || address.is_unspecified() || address.is_multicast() {
            return Err(Errno::EINVAL);
        }
        if prefix.preferred_lifetime > prefix.valid_lifetime
            || prefix.preferred_until > prefix.valid_until
        {
            return Err(Errno::EINVAL);
        }
        self.add(
            offset,
            NDiscOption::Prefix(NDiscPrefix { address, ..prefix }),
        )
    }

    pub fn set_prefix(&mut self, prefix: NDiscPrefix) -> Result {
        self.add_prefix(0, prefix)
    }

    fn parse_prefix(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[
            _,
            _,
            prefixlen,
            mut flags,
            v0,
            v1,
            v2,
            v3,
            p0,
            p1,
            p2,
            p3,
            _,
            _,
            _,
            _,
            ref address @ ..,
        ] = opt
        else {
            return Err(Errno::EBADMSG);
        };
        let address: [u8; 16] = address.try_into().ok().ok_or(Errno::EBADMSG)?;
        // Only interface identifiers of 64 bits are supported for autoconfiguration.
        if prefixlen != 64 {
            flags &= !ND_OPT_PI_FLAG_AUTO;
        }
        self.add_prefix(
            offset,
            NDiscPrefix {
                flags,
                prefixlen,
                address: address.into(),
                valid_lifetime: u32_sec_to_usec(u32::from_be_bytes([v0, v1, v2, v3]), true),
                preferred_lifetime: u32_sec_to_usec(u32::from_be_bytes([p0, p1, p2, p3]), true),
                valid_until: USEC_INFINITY,
                preferred_until: USEC_INFINITY,
            },
        )
    }

    /// `None` removes the option.
    pub fn add_redirected_header(&mut self, offset: usize, hdr: Option<Ip6Header>) -> Result {
        match hdr {
            Some(hdr) => self.add(offset, NDiscOption::RedirectedHeader(hdr)),
            None => {
                self.remove_by_type(SD_NDISC_OPTION_REDIRECTED_HEADER);
                Ok(())
            }
        }
    }

    fn parse_redirected_header(&mut self, offset: usize, opt: &[u8]) -> Result {
        // Only the header of the packet that follows.
        let hdr = opt
            .get(8..)
            .and_then(|p| p.first_chunk())
            .ok_or(Errno::EBADMSG)?;
        self.add_redirected_header(offset, Some(*hdr))
    }

    pub fn add_mtu(&mut self, offset: usize, mtu: u32) -> Result {
        if mtu < IPV6_MIN_MTU {
            return Err(Errno::EINVAL);
        }
        self.add(offset, NDiscOption::Mtu(mtu))
    }

    pub fn set_mtu(&mut self, mtu: u32) -> Result {
        self.add_mtu(0, mtu)
    }

    fn parse_mtu(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, _, _, a, b, c, d] = opt else {
            return Err(Errno::EBADMSG);
        };
        self.add_mtu(offset, u32::from_be_bytes([a, b, c, d]))
    }

    pub fn add_home_agent(&mut self, offset: usize, home_agent: NDiscHomeAgent) -> Result {
        if home_agent.lifetime > Usec::from(u16::MAX) * USEC_PER_SEC {
            return Err(Errno::EINVAL);
        }
        self.add(offset, NDiscOption::HomeAgent(home_agent))
    }

    pub fn set_home_agent(&mut self, home_agent: NDiscHomeAgent) -> Result {
        self.add_home_agent(0, home_agent)
    }

    fn parse_home_agent(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, _, _, p0, p1, l0, l1] = opt else {
            return Err(Errno::EBADMSG);
        };
        self.add_home_agent(
            offset,
            NDiscHomeAgent {
                preference: u16::from_be_bytes([p0, p1]),
                lifetime: u16_sec_to_usec(u16::from_be_bytes([l0, l1]), false),
                valid_until: USEC_INFINITY,
            },
        )
    }

    pub fn add_route(&mut self, offset: usize, route: NDiscRoute) -> Result {
        if route.prefixlen > 128 {
            return Err(Errno::EINVAL);
        }
        // RFC 4191 section 2.3: "If the Reserved (10) value is received, the Route Information Option MUST be ignored."
        if !matches!(
            route.preference,
            SD_NDISC_PREFERENCE_LOW | SD_NDISC_PREFERENCE_MEDIUM | SD_NDISC_PREFERENCE_HIGH
        ) {
            return Err(Errno::EINVAL);
        }
        let address = in6_addr_mask(route.address, route.prefixlen);
        self.add(offset, NDiscOption::Route(NDiscRoute { address, ..route }))
    }

    pub fn set_route(&mut self, route: NDiscRoute) -> Result {
        self.add_route(0, route)
    }

    fn parse_route(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, prefixlen, preference, l0, l1, l2, l3, ref prefix @ ..] = opt else {
            return Err(Errno::EBADMSG);
        };
        if !matches!(prefix.len(), 0 | 8 | 16)
            || prefixlen > 128
            || prefix.len() < usize::from(prefixlen.div_ceil(64)) * 8
        {
            return Err(Errno::EBADMSG);
        }
        let mut address = [0; 16];
        address.iter_mut().zip(prefix).for_each(|(a, b)| *a = *b);
        self.add_route(
            offset,
            NDiscRoute {
                preference: (preference >> 3) & 0x03,
                prefixlen,
                address: address.into(),
                lifetime: u32_sec_to_usec(u32::from_be_bytes([l0, l1, l2, l3]), true),
                valid_until: USEC_INFINITY,
            },
        )
    }

    pub fn add_rdnss(&mut self, offset: usize, rdnss: NDiscRdnss) -> Result {
        if rdnss.addresses.is_empty() {
            return Err(Errno::EINVAL);
        }
        self.add(offset, NDiscOption::Rdnss(rdnss))
    }

    pub fn set_rdnss(&mut self, rdnss: NDiscRdnss) -> Result {
        self.add_rdnss(0, rdnss)
    }

    fn parse_rdnss(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, _, _, l0, l1, l2, l3, ref addresses @ ..] = opt else {
            return Err(Errno::EBADMSG);
        };
        let (addresses, rest) = addresses.as_chunks::<16>();
        if addresses.is_empty() || !rest.is_empty() {
            return Err(Errno::EBADMSG);
        }
        self.add_rdnss(
            offset,
            NDiscRdnss {
                addresses: addresses.iter().map(|a| (*a).into()).collect(),
                lifetime: u32_sec_to_usec(u32::from_be_bytes([l0, l1, l2, l3]), true),
                valid_until: USEC_INFINITY,
            },
        )
    }

    /// The flags are 48 bits, above the 8 bits in the header of the message.
    pub fn add_flags_extension(&mut self, offset: usize, flags: u64) -> Result {
        if flags & 0x00ff_ffff_ffff_ff00 != flags {
            return Err(Errno::EINVAL);
        }
        self.add(offset, NDiscOption::FlagsExtension(flags))
    }

    fn parse_flags_extension(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, a, b, c, d, e, f] = opt else {
            return Err(Errno::EBADMSG);
        };
        self.add_flags_extension(offset, u64::from_le_bytes([0, a, b, c, d, e, f, 0]))
    }

    /// An invalid name is noticed only when the option is built.
    pub fn add_dnssl(&mut self, offset: usize, dnssl: NDiscDnssl) -> Result {
        if dnssl.domains.is_empty()
            || dnssl
                .domains
                .iter()
                .any(|s| is_localhost(s) || dns_name_is_root(s))
        {
            return Err(Errno::EINVAL);
        }
        self.add(offset, NDiscOption::Dnssl(dnssl))
    }

    pub fn set_dnssl(&mut self, dnssl: NDiscDnssl) -> Result {
        self.add_dnssl(0, dnssl)
    }

    fn parse_dnssl(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, _, _, l0, l1, l2, l3, ref rest @ ..] = opt else {
            return Err(Errno::EBADMSG);
        };
        if rest.len() < 8 {
            return Err(Errno::EBADMSG);
        }
        let mut rest = rest;
        let mut domains = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        while let Some((&c, tail)) = rest.split_first() {
            rest = tail;
            if c == 0 {
                if !labels.is_empty() {
                    let normalized = dns_name_normalize(&labels.join("."), DnsLabelFlags::empty())?;
                    if !is_localhost(&normalized) && !dns_name_is_root(&normalized) {
                        domains.push(normalized);
                    }
                    labels.clear();
                }
                continue;
            }
            // Compression is not allowed.
            if usize::from(c) > DNS_LABEL_MAX {
                return Err(Errno::EBADMSG);
            }
            // There has to be something behind it, at least the end of the name.
            let (label, tail) = rest
                .split_at_checked(c.into())
                .filter(|(_, tail)| !tail.is_empty())
                .ok_or(Errno::EBADMSG)?;
            rest = tail;
            labels.push(dns_label_escape(label)?);
        }
        self.add_dnssl(
            offset,
            NDiscDnssl {
                domains,
                lifetime: u32_sec_to_usec(u32::from_be_bytes([l0, l1, l2, l3]), true),
                valid_until: USEC_INFINITY,
            },
        )
    }

    pub fn add_captive_portal(&mut self, offset: usize, portal: &str) -> Result {
        if portal.is_empty() || !in_charset(portal, &[URI_RESERVED, URI_UNRESERVED].concat()) {
            return Err(Errno::EINVAL);
        }
        self.add(offset, NDiscOption::CaptivePortal(portal.into()))
    }

    pub fn set_captive_portal(&mut self, portal: &str) -> Result {
        self.add_captive_portal(0, portal)
    }

    fn parse_captive_portal(&mut self, offset: usize, opt: &[u8]) -> Result {
        let portal = opt
            .get(2..)
            .and_then(|p| p.split(|c| *c == 0).next())
            .ok_or(Errno::EBADMSG)?;
        if portal.is_empty() {
            return Err(Errno::EBADMSG);
        }
        // Padding with zeroes to a multiple of 8 is expected, but not that something follows them.
        if ![2, 3]
            .iter()
            .any(|n| (portal.len() + n).next_multiple_of(8) == opt.len())
        {
            return Err(Errno::EBADMSG);
        }
        self.add_captive_portal(
            offset,
            std::str::from_utf8(portal).ok().ok_or(Errno::EINVAL)?,
        )
    }

    pub fn add_prefix64(&mut self, offset: usize, prefix64: NDiscPrefix64) -> Result {
        pref64_prefix_length_to_plc(prefix64.prefixlen)?;
        if prefix64.lifetime > PREF64_MAX_LIFETIME_USEC {
            return Err(Errno::EINVAL);
        }
        let prefix = in6_addr_mask(prefix64.prefix, prefix64.prefixlen);
        self.add(
            offset,
            NDiscOption::Prefix64(NDiscPrefix64 { prefix, ..prefix64 }),
        )
    }

    pub fn set_prefix64(&mut self, prefix64: NDiscPrefix64) -> Result {
        self.add_prefix64(0, prefix64)
    }

    fn parse_prefix64(&mut self, offset: usize, opt: &[u8]) -> Result {
        let &[_, _, l0, l1, ref bits @ ..] = opt else {
            return Err(Errno::EBADMSG);
        };
        let bits: [u8; 12] = bits.try_into().ok().ok_or(Errno::EBADMSG)?;
        let (prefixlen, lifetime) = pref64_lifetime_and_plc_parse(u16::from_be_bytes([l0, l1]))?;
        let mut prefix = [0; 16];
        prefix[..12].copy_from_slice(&bits);
        self.add_prefix64(
            offset,
            NDiscPrefix64 {
                prefixlen,
                prefix: prefix.into(),
                lifetime,
                valid_until: USEC_INFINITY,
            },
        )
    }

    pub fn add_encrypted_dns(&mut self, offset: usize, dnr: NDiscDnr) -> Result {
        self.add(offset, NDiscOption::EncryptedDns(dnr))
    }

    pub fn set_encrypted_dns(&mut self, dnr: NDiscDnr) -> Result {
        self.add_encrypted_dns(0, dnr)
    }

    fn parse_encrypted_dns(&mut self, offset: usize, opt: &[u8]) -> Result {
        fn split(data: &[u8], n: usize) -> Result<(&[u8], &[u8])> {
            data.split_at_checked(n).ok_or(Errno::EBADMSG)
        }
        /// A field with its length in front.
        fn field(data: &[u8]) -> Result<(&[u8], &[u8])> {
            let (n, rest) = data.split_first_chunk().ok_or(Errno::EBADMSG)?;
            split(rest, u16::from_be_bytes(*n).into())
        }
        let is_padding = |data: &[u8]| data.len() < 8 && data.iter().all(|b| *b == 0);

        let &[_, _, p0, p1, l0, l1, l2, l3, ref rest @ ..] = opt else {
            return Err(Errno::EBADMSG);
        };
        if rest.len() < 8 {
            return Err(Errno::EBADMSG);
        }
        let priority = u16::from_be_bytes([p0, p1]);
        if priority == 0 {
            // Alias mode is not allowed.
            return Err(Errno::EBADMSG);
        }

        let (mut name, rest) = field(rest)?;
        let auth_name = dns_name_from_wire_format(&mut name)?;
        if auth_name.is_empty() || !name.is_empty() || !dns_name_is_valid_ldh(&auth_name) {
            return Err(Errno::EBADMSG);
        }
        if is_padding(rest) {
            log_debug!("Received ADN-only encrypted DNS option, ignoring.");
            return Err(Errno::EOPNOTSUPP);
        }

        let (addrs, rest) = field(rest)?;
        let (addrs, partial) = addrs.as_chunks::<16>();
        let addrs: Vec<IpAddr> = addrs.iter().map(|a| Ipv6Addr::from(*a).into()).collect();
        if addrs.is_empty()
            || !partial.is_empty()
            || addrs.iter().any(|a| a.is_multicast() || a.is_loopback())
        {
            return Err(Errno::EBADMSG);
        }

        let (svc_params, rest) = field(rest)?;
        let mut resolver = DnsResolver {
            priority,
            auth_name: Some(auth_name),
            family: libc::AF_INET6,
            addrs,
            ..Default::default()
        };
        if !dnr_parse_svc_params(svc_params, &mut resolver)? {
            // It is valid, but nothing we support.
            return Err(Errno::EOPNOTSUPP);
        }
        if !is_padding(rest) {
            return Err(Errno::EBADMSG);
        }
        self.add_encrypted_dns(
            offset,
            NDiscDnr {
                resolver,
                lifetime: u32_sec_to_usec(u32::from_be_bytes([l0, l1, l2, l3]), true),
                valid_until: USEC_INFINITY,
            },
        )
    }

    /// `ndisc_parse_options()`. Options that are not valid are skipped.
    pub fn parse(packet: &Icmp6Packet) -> Result<Self> {
        let header_size = ndisc_header_size(packet.get_type()?).ok_or(Errno::EBADMSG)?;
        if packet.raw_packet.len() < header_size {
            return Err(Errno::EBADMSG);
        }
        let mut options = Self::default();
        let mut offset = header_size;
        while offset < packet.raw_packet.len() {
            let opt = ndisc_option_parse(packet, offset)
                .map_err(|r| log_debug_errno!(r, "Failed to parse NDisc option header"))?;
            let option_type = opt[0];
            let r = match option_type {
                0 => Err(Errno::EBADMSG),
                SD_NDISC_OPTION_SOURCE_LL_ADDRESS | SD_NDISC_OPTION_TARGET_LL_ADDRESS => {
                    options.parse_link_layer_address(offset, opt)
                }
                SD_NDISC_OPTION_PREFIX_INFORMATION => options.parse_prefix(offset, opt),
                SD_NDISC_OPTION_REDIRECTED_HEADER => options.parse_redirected_header(offset, opt),
                SD_NDISC_OPTION_MTU => options.parse_mtu(offset, opt),
                SD_NDISC_OPTION_HOME_AGENT => options.parse_home_agent(offset, opt),
                SD_NDISC_OPTION_ROUTE_INFORMATION => options.parse_route(offset, opt),
                SD_NDISC_OPTION_RDNSS => options.parse_rdnss(offset, opt),
                SD_NDISC_OPTION_FLAGS_EXTENSION => options.parse_flags_extension(offset, opt),
                SD_NDISC_OPTION_DNSSL => options.parse_dnssl(offset, opt),
                SD_NDISC_OPTION_CAPTIVE_PORTAL => options.parse_captive_portal(offset, opt),
                SD_NDISC_OPTION_PREF64 => options.parse_prefix64(offset, opt),
                SD_NDISC_OPTION_ENCRYPTED_DNS => options.parse_encrypted_dns(offset, opt),
                t => options.add(offset, NDiscOption::Unsupported(t)),
            };
            if let Err(r) = r {
                log_debug_errno!(r, "Failed to parse NDisc option {option_type}, ignoring");
            }
            offset += opt.len();
        }
        Ok(options)
    }
}

/// The option at the offset, with its header, so it has at least 8 bytes. `ESPIPE` at the end of the packet.
pub fn ndisc_option_parse(packet: &Icmp6Packet, offset: usize) -> Result<&[u8]> {
    match packet.raw_packet.get(offset..) {
        Some([]) => Err(Errno::ESPIPE),
        Some(&[_, n, ..]) if n != 0 => packet
            .raw_packet
            .get(offset..offset + usize::from(n) * 8)
            .ok_or(Errno::EBADMSG),
        _ => Err(Errno::EBADMSG),
    }
}

/// Of the structs in `netinet/icmp6.h`.
fn ndisc_header_size(icmp6_type: u8) -> Option<usize> {
    match icmp6_type {
        ND_ROUTER_SOLICIT => Some(8),
        ND_ROUTER_ADVERT => Some(16),
        ND_NEIGHBOR_SOLICIT | ND_NEIGHBOR_ADVERT => Some(24),
        ND_REDIRECT => Some(40),
        _ => None,
    }
}

/// `hdr` starts with the header of the message, which has the size that belongs to its type.
pub fn ndisc_send(
    fd: BorrowedFd<'_>,
    dst: Ipv6Addr,
    hdr: &[u8],
    options: &NDiscOptions,
    timestamp: Usec,
) -> Result {
    let mut list: Vec<&NDiscOption> = options.iter().collect();
    list.sort_by(|a, b| a.compare_func(b));

    let size = hdr
        .first()
        .and_then(|t| ndisc_header_size(*t))
        .ok_or(Errno::EINVAL)?;
    let mut packet = hdr.get(..size).ok_or(Errno::EINVAL)?.to_vec();
    for option in list {
        match option.build(timestamp) {
            Some(Ok(buf)) => packet.extend(buf),
            Some(Err(r)) => {
                log_debug_errno!(
                    r,
                    "Failed to build NDisc option {}, ignoring",
                    option.option_type()
                );
            }
            None => {}
        }
    }
    icmp6_send(fd, dst, &packet)
}
