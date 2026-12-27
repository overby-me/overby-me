use std::net::Ipv4Addr;

/// `sd_dhcp_route`, a route that a DHCPv4 server announces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpRoute {
    pub dst_addr: Ipv4Addr,
    pub gw_addr: Ipv4Addr,
    pub dst_prefixlen: u8,
}
