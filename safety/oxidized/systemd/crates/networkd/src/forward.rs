//! The types of the libraries, for our manager.

pub use libsystemd_network::dhcp6_option::Dhcp6Option;
pub use libsystemd_network::network_util::{
    AddressFamily, LinkAddressState, LinkCarrierState, LinkOnlineState, LinkOperationalState,
    LinkOperationalStateRange,
};
pub use libsystemd_network::sd_dhcp_lease::DhcpLease;
pub use libsystemd_network::sd_dhcp6_lease::Dhcp6Lease;
pub use libsystemd_network::sd_dns_resolver::DnsResolver;
pub use libsystemd_network::sd_ndisc_redirect::NDiscRedirect;
pub use libsystemd_network::sd_ndisc_router::NDiscRouter;
pub use libsystemd_network::tlv_util::Tlv;

use crate::prelude::*;
pub use crate::resolve_util::{DnsOverTlsMode, DnssecMode, ResolveSupport};

pub type DhcpClient = libsystemd_network::sd_dhcp_client::DhcpClient<Manager>;
pub type DhcpRelay = libsystemd_network::sd_dhcp_relay::DhcpRelay<Manager>;
pub type DhcpRelayInterface = libsystemd_network::dhcp_relay_interface::DhcpRelayInterface<Manager>;
pub type LldpRx = libsystemd_network::sd_lldp_rx::LldpRx<Manager>;
pub type LldpTx = libsystemd_network::sd_lldp_tx::LldpTx<Manager>;
pub type DhcpServer = libsystemd_network::sd_dhcp_server::DhcpServer<Manager>;
pub type Ipv4Acd = libsystemd_network::sd_ipv4acd::Ipv4Acd<Manager>;
pub type Ipv4LL = libsystemd_network::sd_ipv4ll::Ipv4LL<Manager>;
pub type Dhcp6Client = libsystemd_network::sd_dhcp6_client::Dhcp6Client<Manager>;
pub type NDisc = libsystemd_network::sd_ndisc::NDisc<Manager>;
pub type Radv = libsystemd_network::sd_radv::Radv<Manager>;

/// Called with the result once a reload or the like is done, to reply to whoever asked for it.
pub type ReloadReply = Rc<dyn Fn(&mut Manager, Result)>;

pub type NftSetContext = Vec<sd_netlink::firewall_util::NftSet>;

/// `SD_DUID_TYPE_*`
pub type DuidType = u16;
