//! `src/shared/local-addresses.c`: the addresses of this host.

use std::cmp::Ordering;
use std::net::IpAddr;

use sd_basic::{Errno, Result};
use sd_netlink::netlink_types_rtnl::{IFA_ADDRESS, IFA_FLAGS, IFA_LOCAL};
use sd_netlink::{Message, Netlink};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalAddress {
    pub ifindex: i32,
    pub scope: u8,
    pub address: IpAddr,
}

/// As in `struct local_address`, for the child in the namespace of a machine.
const WIRE_SIZE: usize = 22;

impl LocalAddress {
    pub fn family(&self) -> i32 {
        if self.address.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        match self.address {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        }
    }

    pub fn to_wire(self) -> Vec<u8> {
        let mut buf = self.ifindex.to_ne_bytes().to_vec();
        buf.push(self.scope);
        buf.push(self.family() as u8);
        buf.extend(self.bytes());
        buf.resize(WIRE_SIZE, 0);
        buf
    }

    pub fn from_wire(buf: &[u8]) -> Result<Self> {
        let buf: &[u8; WIRE_SIZE] = buf.try_into().map_err(|_wrong_size| Errno::EIO)?;
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&buf[6..]);
        let address = match i32::from(buf[5]) {
            libc::AF_INET => IpAddr::from([octets[0], octets[1], octets[2], octets[3]]),
            libc::AF_INET6 => IpAddr::from(octets),
            _ => return Err(Errno::EIO),
        };
        Ok(Self {
            ifindex: i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]),
            scope: buf[4],
            address,
        })
    }
}

/// IPv4 before IPv6, then the lowest scope and interface index first.
fn address_compare(a: &LocalAddress, b: &LocalAddress) -> Ordering {
    a.address
        .is_ipv6()
        .cmp(&b.address.is_ipv6())
        .then(a.scope.cmp(&b.scope))
        .then(a.ifindex.cmp(&b.ifindex))
        .then_with(|| a.bytes().cmp(&b.bytes()))
}

fn parse_address(m: &Message, ifindex: i32, af: i32) -> Result<Option<LocalAddress>> {
    m.errno()?;
    if m.message_type() != libc::RTM_NEWADDR {
        return Ok(None);
    }
    let ifi = m.addr_get_ifindex()?;
    if ifindex > 0 && ifi != ifindex {
        return Ok(None);
    }
    let family = m.addr_get_family()?;
    if !matches!(family, libc::AF_INET | libc::AF_INET6) || (af != libc::AF_UNSPEC && af != family)
    {
        return Ok(None);
    }
    let flags = m.read_u32(IFA_FLAGS)?;
    if flags & (libc::IFA_F_DEPRECATED | libc::IFA_F_TENTATIVE) != 0 {
        return Ok(None);
    }
    let scope = m.addr_get_scope()?;
    if ifindex == 0 && matches!(scope, libc::RT_SCOPE_HOST | libc::RT_SCOPE_NOWHERE) {
        return Ok(None);
    }
    let address = m
        .read_in_addr(IFA_LOCAL, family)
        .or_else(|_| m.read_in_addr(IFA_ADDRESS, family));
    Ok(address.ok().map(|address| LocalAddress {
        ifindex: ifi,
        scope,
        address,
    }))
}

/// All but those that are only for the host itself, or with `ifindex` all of one interface. The namespace is that of
/// `context`, a connection to rtnetlink, if there is one.
pub fn local_addresses(
    context: Option<&Netlink>,
    ifindex: i32,
    af: i32,
) -> Result<Vec<LocalAddress>> {
    let mut own = None;
    let rtnl = match context {
        Some(rtnl) => rtnl,
        None => own.insert(Netlink::open()?),
    };
    let mut req = Message::new_addr(rtnl, libc::RTM_GETADDR, ifindex, af)?;
    req.set_request_dump(true)?;
    let mut list = Vec::new();
    for m in rtnl.call_dump(&mut req, 0)? {
        list.extend(parse_address(&m, ifindex, af)?);
    }
    list.sort_by(address_compare);
    list.dedup();
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::sysctl_util::sysctl_write_ip_property_boolean;

    #[test]
    fn wire() {
        for a in ["10.1.2.3", "fe80::1"] {
            let a = LocalAddress {
                ifindex: 77,
                scope: 253,
                address: a.parse().unwrap(),
            };
            assert_eq!(LocalAddress::from_wire(&a.to_wire()), Ok(a));
        }
        assert_eq!(LocalAddress::from_wire(&[0; 5]), Err(Errno::EIO));
    }

    // test-local-addresses.c
    #[test]
    fn order() {
        let a = |ifindex, scope, a: &str| LocalAddress {
            ifindex,
            scope,
            address: a.parse().unwrap(),
        };
        let mut l = [
            a(1, 0, "::1"),
            a(2, 253, "10.0.0.1"),
            a(3, 0, "10.0.0.2"),
            a(2, 0, "10.0.0.3"),
        ];
        l.sort_by(address_compare);
        assert_eq!(
            l.map(|a| a.address.to_string()),
            ["10.0.0.3", "10.0.0.2", "10.0.0.1", "::1"]
        );
    }

    // test-local-addresses.c, without the gateways and outbound addresses. This part only reads.
    #[test]
    fn of_this_host() {
        for ifindex in [0, 1] {
            for af in [libc::AF_INET, libc::AF_INET6, libc::AF_UNSPEC] {
                let l = local_addresses(None, ifindex, af).unwrap();
                assert!(l.iter().all(|a| af == libc::AF_UNSPEC || a.family() == af));
                assert!(l.iter().all(|a| ifindex == 0 || a.ifindex == ifindex));
            }
        }
    }

    #[test]
    #[ignore = "makes an interface, for root in a virtual machine"]
    fn with_dummy() {
        use sd_netlink::netlink_types_rtnl::*;

        const NAME: &str = "test-local-addr";
        const ADDRESSES: [&str; 3] = [
            "10.123.123.123",
            "2001:db8:0:123::123",
            "2001:db8:1:123::123",
        ];
        assert!(sd_netlink::testing::may_change_kernel());

        let rtnl = Netlink::open().unwrap();
        let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 0).unwrap();
        m.append_string(IFLA_IFNAME, NAME).unwrap();
        m.open_container(IFLA_LINKINFO).unwrap();
        m.append_string(IFLA_INFO_KIND, "dummy").unwrap();
        m.close_container().unwrap();
        rtnl.call(&mut m, 0).unwrap();
        let ifindex = nix::net::if_::if_nametoindex(NAME).unwrap() as i32;

        // Otherwise there may be no IPv6.
        sysctl_write_ip_property_boolean(libc::AF_INET6, Some(NAME), "disable_ipv6", false, None)
            .unwrap();
        let mut m = Message::new_link(&rtnl, RTM_SETLINK, ifindex).unwrap();
        m.link_set_flags(libc::IFF_UP as u32, libc::IFF_UP as u32)
            .unwrap();
        rtnl.call(&mut m, 0).unwrap();

        for address in ADDRESSES {
            let address: IpAddr = address.parse().unwrap();
            let (af, prefixlen) = if address.is_ipv4() {
                (libc::AF_INET, 16)
            } else {
                (libc::AF_INET6, 64)
            };
            let mut m = Message::new_addr_update(&rtnl, ifindex, af).unwrap();
            m.addr_set_scope(libc::RT_SCOPE_UNIVERSE).unwrap();
            m.addr_set_prefixlen(prefixlen).unwrap();
            m.append_in_addr(IFA_LOCAL, address).unwrap();
            if address.is_ipv6() {
                m.append_u32(IFA_FLAGS, libc::IFA_F_NODAD).unwrap();
            }
            rtnl.call(&mut m, 0).unwrap();
        }

        for request_ifindex in [0, ifindex] {
            for af in [libc::AF_UNSPEC, libc::AF_INET, libc::AF_INET6] {
                let l = local_addresses(Some(&rtnl), request_ifindex, af).unwrap();
                for address in ADDRESSES {
                    let address: IpAddr = address.parse().unwrap();
                    let a = LocalAddress {
                        ifindex,
                        scope: libc::RT_SCOPE_UNIVERSE,
                        address,
                    };
                    assert_eq!(
                        l.contains(&a),
                        af == libc::AF_UNSPEC || a.family() == af,
                        "{address}"
                    );
                }
            }
        }

        let mut m = Message::new_link(&rtnl, RTM_DELLINK, ifindex).unwrap();
        rtnl.call(&mut m, 0).unwrap();
    }
}
