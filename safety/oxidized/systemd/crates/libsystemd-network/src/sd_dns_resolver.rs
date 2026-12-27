//! Resolvers with encrypted transports that a network advertises, "DNR", RFC 9463.

use std::cmp::Ordering;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sd_basic::socket_netlink::InAddrFull;
use sd_basic::string_util::{MakeCStringMode, URI_RESERVED, URI_UNRESERVED, make_cstring};
use sd_basic::{Errno, Result};

bitflags::bitflags! {
    /// `sd_dns_alpn_flags`
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DnsAlpnFlags: u64 {
        /// Has no ALPN. Whether a resolver offers it we are not told.
        const DO53 = 1 << 0;
        const HTTP_2_TLS = 1 << 1;
        const HTTP_3 = 1 << 2;
        const DOT = 1 << 3;
        const DOQ = 1 << 4;
    }
}

/// `sd_dns_resolver`. Two of them are the same if they are equal, there is no function to hash them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct DnsResolver {
    pub priority: u16,
    pub auth_name: Option<String>,
    pub family: i32,
    /// All of the same family.
    pub addrs: Vec<IpAddr>,
    pub transports: DnsAlpnFlags,
    /// 0 is the default one of the transport.
    pub port: u16,
    pub dohpath: Option<String>,
}

pub fn dns_resolver_prio_compare(a: &DnsResolver, b: &DnsResolver) -> Ordering {
    a.priority.cmp(&b.priority)
}

impl DnsResolver {
    /// Without a name only unencrypted DNS is possible.
    pub fn get_adn(&self) -> Result<&str> {
        self.auth_name.as_deref().ok_or(Errno::ENODATA)
    }

    /// `EINVAL` if it has IPv6 addresses, `ENODATA` if it has none.
    pub fn get_inet_addresses(&self) -> Result<Vec<Ipv4Addr>> {
        if self.family != libc::AF_INET {
            return Err(Errno::EINVAL);
        }
        let addrs = self
            .addrs
            .iter()
            .filter_map(|a| {
                if let IpAddr::V4(a) = a {
                    Some(*a)
                } else {
                    None
                }
            })
            .collect();
        if self.addrs.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(addrs)
        }
    }

    /// `EINVAL` if it has IPv4 addresses, `ENODATA` if it has none.
    pub fn get_inet6_addresses(&self) -> Result<Vec<Ipv6Addr>> {
        if self.family != libc::AF_INET6 {
            return Err(Errno::EINVAL);
        }
        let addrs = self
            .addrs
            .iter()
            .filter_map(|a| {
                if let IpAddr::V6(a) = a {
                    Some(*a)
                } else {
                    None
                }
            })
            .collect();
        if self.addrs.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(addrs)
        }
    }

    pub fn get_alpn(&self) -> Result<DnsAlpnFlags> {
        if self.transports.is_empty() {
            Err(Errno::ENODATA)
        } else {
            Ok(self.transports)
        }
    }

    /// Only those with HTTP have it.
    pub fn get_dohpath(&self) -> Result<&str> {
        self.dohpath.as_deref().ok_or(Errno::ENODATA)
    }
}

pub fn dns_resolver_transports_to_strv(transports: DnsAlpnFlags) -> Vec<&'static str> {
    [
        (DnsAlpnFlags::HTTP_2_TLS, "h2"),
        (DnsAlpnFlags::HTTP_3, "h3"),
        (DnsAlpnFlags::DOT, "dot"),
        (DnsAlpnFlags::DOQ, "doq"),
    ]
    .into_iter()
    .filter_map(|(flag, name)| transports.contains(flag).then_some(name))
    .collect()
}

const DNS_SVC_PARAM_KEY_MANDATORY: u16 = 0;
pub const DNS_SVC_PARAM_KEY_ALPN: u16 = 1;
pub const DNS_SVC_PARAM_KEY_PORT: u16 = 3;
const DNS_SVC_PARAM_KEY_IPV4HINT: u16 = 4;
const DNS_SVC_PARAM_KEY_IPV6HINT: u16 = 6;
pub const DNS_SVC_PARAM_KEY_DOHPATH: u16 = 7;

fn parse_alpn(mut value: &[u8]) -> Result<DnsAlpnFlags> {
    let mut transports = DnsAlpnFlags::empty();
    while let Some((len, rest)) = value.split_first() {
        let (name, rest) = rest
            .split_at_checked(usize::from(*len))
            .ok_or(Errno::EBADMSG)?;
        transports |= match name {
            b"dot" => DnsAlpnFlags::DOT,
            b"h2" => DnsAlpnFlags::HTTP_2_TLS,
            b"h3" => DnsAlpnFlags::HTTP_3,
            b"doq" => DnsAlpnFlags::DOQ,
            _ => DnsAlpnFlags::empty(),
        };
        value = rest;
    }
    Ok(transports)
}

/// Sets transports, port and path. False if the parameters are valid, but there is no transport that we know.
pub fn dnr_parse_svc_params(mut option: &[u8], resolver: &mut DnsResolver) -> Result<bool> {
    let mut transports = None;
    let mut port = 0;
    let mut dohpath = None;

    let mut lastkey = 0;
    while !option.is_empty() {
        let Some(([k0, k1, l0, l1], rest)) = option.split_first_chunk() else {
            return Err(Errno::EBADMSG);
        };
        let key = u16::from_be_bytes([*k0, *k1]);
        // RFC 9460, section 2.2: they come in strictly increasing order.
        if lastkey >= key {
            return Err(Errno::EBADMSG);
        }
        lastkey = key;
        let plen = u16::from_be_bytes([*l0, *l1]);
        let (value, rest) = rest.split_at_checked(plen.into()).ok_or(Errno::EBADMSG)?;

        match key {
            // The keys that have to be understood are not to be listed, and others we do not understand.
            DNS_SVC_PARAM_KEY_MANDATORY if !value.is_empty() => return Err(Errno::EBADMSG),
            DNS_SVC_PARAM_KEY_ALPN => {
                if value.is_empty() {
                    return Ok(false);
                }
                transports = Some(parse_alpn(value)?);
            }
            DNS_SVC_PARAM_KEY_PORT => {
                port = u16::from_be_bytes(value.try_into().ok().ok_or(Errno::EBADMSG)?);
                // For the default the parameter is left out.
                if port == 0 {
                    return Err(Errno::EBADMSG);
                }
            }
            // RFC 9463, section 5.1: they must not be there.
            DNS_SVC_PARAM_KEY_IPV4HINT | DNS_SVC_PARAM_KEY_IPV6HINT => return Err(Errno::EBADMSG),
            DNS_SVC_PARAM_KEY_DOHPATH => {
                let path = make_cstring(value, MakeCStringMode::RefuseTrailingNul)
                    .ok()
                    .ok_or(Errno::EBADMSG)?;
                // It is a URI template. That is not parsed, but the characters are checked.
                let valid = |c: &u8| {
                    [URI_RESERVED, URI_UNRESERVED, "{}"]
                        .iter()
                        .any(|charset| charset.as_bytes().contains(c))
                };
                if !path.iter().all(valid) {
                    return Err(Errno::EBADMSG);
                }
                dohpath = Some(
                    String::from_utf8(path.to_vec())
                        .ok()
                        .ok_or(Errno::EBADMSG)?,
                );
            }
            _ => {}
        }
        option = rest;
    }

    let transports = transports.ok_or(Errno::EBADMSG)?;
    // RFC 9461, section 5: HTTP needs a path.
    if dohpath.is_none() && transports.intersects(DnsAlpnFlags::HTTP_2_TLS | DnsAlpnFlags::HTTP_3) {
        return Err(Errno::EBADMSG);
    }
    if transports.is_empty() {
        return Ok(false);
    }
    resolver.transports = transports;
    resolver.port = port;
    resolver.dohpath = dohpath;
    Ok(true)
}

/// One for each address of those that offer DNS over TLS.
pub fn dns_resolvers_to_dot_addrs(resolvers: &[DnsResolver]) -> Vec<InAddrFull> {
    let dot = resolvers
        .iter()
        .filter(|res| res.transports.contains(DnsAlpnFlags::DOT));
    dot.flat_map(|res| {
        res.addrs.iter().map(|address| InAddrFull {
            address: *address,
            port: res.port,
            ifindex: 0,
            server_name: res.auth_name.clone(),
        })
    })
    .collect()
}

pub fn dns_resolvers_to_dot_strv(resolvers: &[DnsResolver]) -> Vec<String> {
    dns_resolvers_to_dot_addrs(resolvers)
        .iter()
        .map(ToString::to_string)
        .collect()
}
