//! `src/network/generator/network-generator.c`: what the options of dracut's network module on the kernel command line mean
//! for .network, .netdev and .link files.
//!
//! ```text
//! # .network
//! ip={dhcp|on|any|dhcp6|auto6|either6|link6|link-local}
//! ip=<interface>:{dhcp|on|any|dhcp6|auto6|link6|link-local}[:[<mtu>][:<macaddr>]]
//! ip=<client-IP>:[<peer>]:<gateway-IP>:<netmask>:<client_hostname>:<interface>:{none|off|dhcp|on|any|dhcp6|auto6|link6|ibft|link-local}[:[<mtu>][:<macaddr>]]
//! ip=<client-IP>:[<peer>]:<gateway-IP>:<netmask>:<client_hostname>:<interface>:{none|off|dhcp|on|any|dhcp6|auto6|link6|ibft|link-local}[:[<dns1>][:[<dns2>][:[<ntp>]]]]
//! rd.route=<net>/<netmask>:<gateway>[:<interface>]
//! nameserver=<IP> [nameserver=<IP> ...]
//! rd.peerdns=0
//! BOOTIF=<MAC>
//! rd.bootif=0 # Causes BOOTIF= to be ignored.
//!
//! # .link
//! ifname=<interface>:<MAC>
//! net.ifname_policy=policy1[,policy2,...][,<MAC>] # This is an original rule, not supported by other tools.
//!
//! # .netdev
//! vlan=<vlanname>:<phydevice>
//! bond=<bondname>[:<bondslaves>:[:<options>[:<mtu>]]]
//! team=<teammaster>:<teamslaves> # not supported
//! bridge=<bridgename>:<ethnames>
//!
//! # ignored
//! bootdev=<interface>
//! biosdevname=0
//! rd.neednet=1
//! ```

use std::fmt::{self, Display, Formatter};
use std::net::IpAddr;

use indexmap::IndexMap;
use sd_basic::ether_addr_util::{
    ETHER_ADDR_NULL, EtherAddr, HwAddrData, ether_addr_to_string, hw_addr_is_null,
    hw_addr_is_valid, hw_addr_to_string, hw_addr_to_string_full, parse_ether_addr, parse_hw_addr,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::in_addr_util::{
    in_addr_from_string, in_addr_from_string_auto, in_addr_is_null,
    in_addr_prefix_from_string_auto, in_addr_prefix_to_string, in_addr_to_string,
    in4_addr_netmask_to_prefixlen,
};
use sd_basic::log::LOG_DEBUG;
use sd_basic::parse_util::{parse_boolean, parse_mtu, safe_atou8};
use sd_basic::proc_cmdline::{proc_cmdline_key_streq, proc_cmdline_value_missing};
use sd_basic::socket_util::ifname_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field, string_table};
use sd_net_shared::netif_naming_scheme::{NamePolicy, alternative_names_policy_from_string};
use sd_net_shared::vlan_util::parse_vlanid;

/// The placeholder for the interface that BOOTIF= names.
const BOOTIF: &str = "BOOTIF";

string_table! {
    /// As dracut calls them.
    pub enum DhcpType {
        None = "none",
        Off = "off",
        On = "on",
        Any = "any",
        Dhcp = "dhcp",
        Dhcp6 = "dhcp6",
        Auto6 = "auto6",
        Either6 = "either6",
        Ibft = "ibft",
        Link6 = "link6",
        LinkLocal = "link-local",
    }
}

impl DhcpType {
    fn networkd_dhcp(self) -> &'static str {
        match self {
            Self::On | Self::Any => "yes",
            Self::Dhcp => "ipv4",
            Self::Dhcp6 | Self::Either6 => "ipv6",
            Self::None | Self::Off | Self::Auto6 | Self::Ibft | Self::Link6 | Self::LinkLocal => {
                "no"
            }
        }
    }

    /// `None` leaves the default in effect.
    fn networkd_ipv6ra(self) -> Option<&'static str> {
        matches!(self, Self::None | Self::Off | Self::Link6 | Self::LinkLocal).then_some("no")
    }

    /// `None` leaves the default in effect.
    fn networkd_link_local(self) -> Option<&'static str> {
        match self {
            Self::None | Self::Off => Some("no"),
            Self::Link6 => Some("ipv6"),
            Self::LinkLocal => Some("yes"),
            _ => None,
        }
    }
}

struct Address {
    address: IpAddr,
    prefixlen: u8,
    peer: Option<IpAddr>,
}

#[derive(Clone)]
struct Route {
    dest: Option<(IpAddr, u8)>,
    gateway: Option<IpAddr>,
}

#[derive(Default)]
pub struct Network {
    /// Empty for what applies to all interfaces.
    pub ifname: String,
    match_mac: HwAddrData,
    mac: EtherAddr,
    mtu: u32,
    dhcp_type: Option<DhcpType>,
    dns: Vec<String>,
    vlan: Vec<String>,
    bridge: Option<String>,
    bond: Option<String>,
    ntp: Option<String>,
    hostname: Option<String>,
    dhcp_use_dns: Option<bool>,
    /// The latest first, as the routes.
    addresses: Vec<Address>,
    routes: Vec<Route>,
}

pub struct NetDev {
    pub ifname: String,
    kind: &'static str,
    mtu: u32,
    vlan_id: u16,
}

pub struct Link {
    pub filename: String,
    pub mac: HwAddrData,
    /// Empty if the policies choose the name.
    pub ifname: String,
    policies: Vec<String>,
    alt_policies: Vec<String>,
}

#[derive(Default)]
pub struct Context {
    pub networks_by_name: IndexMap<String, Network>,
    pub netdevs_by_name: IndexMap<String, NetDev>,
    pub links_by_filename: IndexMap<String, Link>,
    /// rd.bootif=0
    skip_bootif: bool,
}

fn word(p: &mut Option<&str>) -> Result<Option<String>> {
    extract_first_word(p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
}

fn mandatory(word: Result<Option<String>>) -> Result<String> {
    word?.ok_or(Errno::EINVAL)
}

fn strempty(p: Option<&str>) -> &str {
    p.unwrap_or_default()
}

fn set(a: Option<IpAddr>) -> Option<IpAddr> {
    a.filter(|a| !in_addr_is_null(*a))
}

impl Context {
    fn network_acquire(&mut self, ifname: &str) -> Result<&mut Network> {
        if !ifname.is_empty() && !ifname_valid(ifname) {
            return Err(log_debug_errno!(
                Errno::EINVAL,
                "Failed to acquire network for '{ifname}'"
            ));
        }
        Ok(self
            .networks_by_name
            .entry(ifname.to_owned())
            .or_insert_with(|| Network {
                ifname: ifname.to_owned(),
                ..Network::default()
            }))
    }

    /// EEXIST if there is one of another kind.
    fn netdev_acquire(&mut self, kind: &'static str, name: &str) -> Result<&mut NetDev> {
        if !self.netdevs_by_name.contains_key(name) && !ifname_valid(name) {
            return Err(Errno::EINVAL);
        }
        let netdev = self
            .netdevs_by_name
            .entry(name.to_owned())
            .or_insert_with(|| NetDev {
                ifname: name.to_owned(),
                kind,
                mtu: 0,
                vlan_id: 0,
            });
        if netdev.kind == kind {
            Ok(netdev)
        } else {
            Err(Errno::EEXIST)
        }
    }

    fn link_new(&mut self, name: Option<&str>, mac: HwAddrData) -> Result<&mut Link> {
        let filename = match name {
            Some(name) if !ifname_valid(name) => return Err(Errno::EINVAL),
            Some(name) => name.to_owned(),
            None if hw_addr_is_null(&mac) => "default".to_owned(),
            None => hw_addr_to_string_full(&mac, false),
        };
        match self.links_by_filename.entry(filename) {
            indexmap::map::Entry::Occupied(_) => Err(Errno::EEXIST),
            indexmap::map::Entry::Vacant(v) => {
                let filename = v.key().clone();
                Ok(v.insert(Link {
                    filename,
                    mac,
                    ifname: name.unwrap_or_default().to_owned(),
                    policies: Vec::new(),
                    alt_policies: Vec::new(),
                }))
            }
        }
    }

    fn network_set_dhcp_type(&mut self, ifname: &str, dhcp_type: &str) -> Result {
        let t = DhcpType::from_string(dhcp_type).ok_or_else(|| {
            log_full_errno_field!(LOG_DEBUG, Errno::EINVAL, "Invalid DHCP type '{dhcp_type}'")
        })?;
        self.network_acquire(ifname)?.dhcp_type = Some(t);
        Ok(())
    }

    fn network_set_hostname(&mut self, ifname: &str, hostname: &str) -> Result {
        if hostname.is_empty() {
            return Ok(());
        }
        if !hostname_is_valid(hostname, ValidHostnameFlags::empty()) {
            log_debug!("Invalid hostname '{hostname}'.");
            return Err(Errno::EINVAL);
        }
        self.network_acquire(ifname)?.hostname = Some(hostname.to_owned());
        Ok(())
    }

    fn network_set_mtu(&mut self, ifname: &str, mtu: &str) -> Result {
        if mtu.is_empty() {
            return Ok(());
        }
        let network = self.network_acquire(ifname)?;
        network.mtu = parse_mtu(libc::AF_UNSPEC, mtu)
            .map_err(|e| log_debug_errno!(e, "Invalid MTU '{mtu}' for '{ifname}'"))?;
        Ok(())
    }

    fn network_set_mac_address(&mut self, ifname: &str, mac: &str) -> Result {
        if mac.is_empty() {
            return Ok(());
        }
        let network = self.network_acquire(ifname)?;
        network.mac = parse_ether_addr(mac).map_err(|e| {
            log_full_errno_field!(LOG_DEBUG, e, "Invalid MAC address '{mac}' for '{ifname}'")
        })?;
        Ok(())
    }

    fn network_set_bootif_mac_address(&mut self, mac: &str) -> Result {
        if mac.is_empty() {
            return Ok(());
        }
        let network = self.network_acquire(BOOTIF)?;
        // PXE boot loaders may put the hardware type in front of it, 01 is ethernet. Others would be possible.
        network.match_mac = parse_hw_addr(mac)
            .or_else(|e| parse_hw_addr(mac.strip_prefix("01-").ok_or(e)?))
            .map_err(|e| {
                log_full_errno_field!(LOG_DEBUG, e, "Invalid MAC address '{mac}' for BOOTIF")
            })?;
        if !hw_addr_is_valid(&network.match_mac, libc::ARPHRD_ETHER) {
            log_debug!("Invalid MAC address '{mac}' for BOOTIF");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    fn network_set_address(&mut self, ifname: &str, address: Address) -> Result {
        if !in_addr_is_null(address.address) {
            self.network_acquire(ifname)?.addresses.insert(0, address);
        }
        Ok(())
    }

    fn network_set_route(&mut self, ifname: &str, route: Route) -> Result {
        if route.dest.is_some_and(|(d, _)| !in_addr_is_null(d)) || route.gateway.is_some() {
            self.network_acquire(ifname)?.routes.insert(0, route);
        }
        Ok(())
    }

    fn network_set_dns(&mut self, ifname: &str, dns: &str) -> Result {
        if dns.is_empty() {
            return Ok(());
        }
        in_addr_from_string_auto(dns).map_err(|e| {
            log_full_errno_field!(LOG_DEBUG, e, "Invalid DNS address '{dns}' for '{ifname}'")
        })?;
        self.network_acquire(ifname)?.dns.push(dns.to_owned());
        Ok(())
    }

    fn network_set_ntp(&mut self, ifname: &str, value: &str) -> Result {
        if value.is_empty() {
            return Ok(());
        }
        in_addr_from_string_auto(value).map_err(|e| {
            log_full_errno_field!(LOG_DEBUG, e, "Invalid NTP address '{value}' for '{ifname}'")
        })?;
        self.network_acquire(ifname)?.ntp = Some(value.to_owned());
        Ok(())
    }

    /// `[<mtu>][:<macaddr>]`
    fn parse_cmdline_ip_mtu_mac(&mut self, ifname: &str, mut p: Option<&str>) -> Result {
        let Some(mtu) = word(&mut p)? else {
            return Ok(());
        };
        self.network_set_mtu(ifname, &mtu)?;
        self.network_set_mac_address(ifname, strempty(p))
    }

    /// `<client-IP>:[<peer>]:<gateway-IP>:<netmask>:<client_hostname>:<interface>:<DHCP type>`, of which only the last is mandatory,
    /// with `[:[<mtu>][:<macaddr>]]` or `[:[<dns1>][:[<dns2>][:[<ntp>]]]]`.
    fn parse_cmdline_ip_address(&mut self, family: i32, value: &str) -> Result {
        let failed =
            |e: Errno, what: &str| log_debug_errno!(e, "Failed to parse {what} in ip={value}");
        let mut p = Some(value);
        let addr = extract_ip_address(family, &mut p).map_err(|e| failed(e, "IP address"))?;
        let peer = extract_ip_address(family, &mut p).map_err(|e| failed(e, "peer address"))?;
        let gateway =
            extract_ip_address(family, &mut p).map_err(|e| failed(e, "gateway address"))?;
        let prefixlen =
            extract_netmask_or_prefixlen(family, &mut p).map_err(|e| failed(e, "netmask"))?;
        let hostname = word(&mut p).map_err(|e| failed(e, "hostname"))?;
        let ifname = mandatory(word(&mut p)).map_err(|e| failed(e, "interface name"))?;
        let dhcp_type = mandatory(word(&mut p)).map_err(|e| failed(e, "DHCP type name"))?;

        if let Some(address) = addr {
            let address = Address {
                address,
                prefixlen,
                peer: set(peer),
            };
            self.network_set_address(&ifname, address)?;
        }
        let route = Route {
            dest: None,
            gateway: set(gateway),
        };
        self.network_set_route(&ifname, route)?;
        self.network_set_hostname(&ifname, &hostname.unwrap_or_default())?;
        self.network_set_dhcp_type(&ifname, &dhcp_type)?;

        // First, try the MTU if an interface name is specified, and then the DNS servers.
        if !ifname.is_empty() && self.parse_cmdline_ip_mtu_mac(&ifname, p).is_ok() {
            return Ok(());
        }
        for _ in 0..2 {
            let dns = extract_ip_address_str(libc::AF_UNSPEC, &mut p)
                .map_err(|e| failed(e, "DNS address"))?;
            let Some(dns) = dns else {
                return Ok(());
            };
            self.network_set_dns(&ifname, &dns)?;
        }
        let ntp = extract_ip_address_str(libc::AF_UNSPEC, &mut p)
            .map_err(|e| failed(e, "NTP address"))?;
        let Some(ntp) = ntp else {
            return Ok(());
        };
        self.network_set_ntp(&ifname, &ntp)?;

        if !strempty(p).is_empty() {
            log_debug!("Unexpected trailing string in 'ip={value}'.");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// `<interface>:{dhcp|on|any|dhcp6|auto6|link6}[:[<mtu>][:<macaddr>]]`
    fn parse_cmdline_ip_interface(&mut self, value: &str) -> Result {
        let mut p = Some(value);
        let ifname = mandatory(word(&mut p))
            .map_err(|e| log_debug_errno!(e, "Failed to parse interface name in ip={value}"))?;
        if ifname.is_empty() {
            log_debug!("Missing interface name in ip={value}.");
            return Err(Errno::EINVAL);
        }
        let dhcp_type = mandatory(word(&mut p))
            .map_err(|e| log_debug_errno!(e, "Failed to parse DHCP type in ip={value}"))?;
        self.network_set_dhcp_type(&ifname, &dhcp_type)?;
        self.parse_cmdline_ip_mtu_mac(&ifname, p)
    }

    fn parse_cmdline_ip(&mut self, value: &str) -> Result {
        if !value.contains(':') {
            return self.network_set_dhcp_type("", value);
        }
        // extract_first_word() eats the trailing separator, so check this earlier.
        if value.ends_with(':') {
            log_debug!("Unexpected trailing colon in 'ip={value}'.");
            return Err(Errno::EINVAL);
        }
        if value.starts_with('[') {
            return self.parse_cmdline_ip_address(libc::AF_INET6, value);
        }
        self.parse_cmdline_ip_address(libc::AF_INET, value)
            .or_else(|_e| self.parse_cmdline_ip_interface(value))
    }

    /// `<net>/<netmask>:<gateway>[:<interface>]`
    fn parse_cmdline_rd_route(&mut self, key: &str, value: &str) -> Result {
        let mut p = Some(value);
        let buf = mandatory(extract_ip_address_str(libc::AF_UNSPEC, &mut p)).map_err(|e| {
            log_debug_errno!(e, "Failed to parse destination address in {key}={value}")
        })?;
        let dest = in_addr_prefix_from_string_auto(&buf)
            .map_err(|e| log_debug_errno!(e, "Failed to parse route destination '{buf}'"))?;
        let gateway = extract_ip_address(in_addr_family(dest.address), &mut p)
            .and_then(|a| a.ok_or(Errno::EINVAL))
            .map_err(|e| log_debug_errno!(e, "Failed to parse gateway address in {key}={value}"))?;
        let route = Route {
            dest: Some((dest.address, dest.prefixlen)),
            gateway: set(Some(gateway)),
        };
        self.network_set_route(strempty(p), route)
    }

    fn parse_cmdline_rd_peerdns(&mut self, value: Option<&str>) -> Result {
        let b = parse_optional_boolean(value)?;
        self.network_acquire("")?.dhcp_use_dns = Some(b);
        Ok(())
    }

    /// `<vlanname>:<phydevice>`
    fn parse_cmdline_vlan(&mut self, key: &str, value: &str) -> Result {
        let mut p = Some(value);
        let name = first_word(&mut p, key, value)?;
        let netdev = self
            .netdev_acquire("vlan", &name)
            .map_err(|e| log_debug_errno!(e, "Failed to acquire VLAN device for '{name}'"))?;
        netdev.vlan_id = extract_vlan_id(&name).map_err(|e| {
            log_debug_errno!(e, "Failed to parse VLAN ID from VLAN device name '{name}'")
        })?;
        let ifname = strempty(p);
        if !ifname.is_empty() {
            self.network_acquire(ifname)?.vlan.push(name);
        }
        Ok(())
    }

    /// `<bridgename>:<ethnames>`
    fn parse_cmdline_bridge(&mut self, key: &str, value: &str) -> Result {
        let mut p = Some(value);
        let name = first_word(&mut p, key, value)?;
        self.netdev_acquire("bridge", &name)
            .map_err(|e| log_debug_errno!(e, "Failed to acquire bridge device for '{name}'"))?;
        self.for_each_slave(p, "bridge", &name, |network| {
            network.bridge = Some(name.clone());
        })
    }

    /// `<bondname>[:<bondslaves>:[:<options>[:<mtu>]]]`
    fn parse_cmdline_bond(&mut self, key: &str, value: &str) -> Result {
        let failed = |e: Errno| log_debug_errno!(e, "Failed to parse {key}={value}");
        let mut p = Some(value);
        let name = first_word(&mut p, key, value)?;
        self.netdev_acquire("bond", &name)
            .map_err(|e| log_debug_errno!(e, "Failed to acquire bond device for '{name}'"))?;

        let slaves = word(&mut p).map_err(failed)?;
        self.for_each_slave(slaves.as_deref(), "bond", &name, |network| {
            network.bond = Some(name.clone());
        })?;

        // The options are not supported, also by upstream.
        word(&mut p).map_err(failed)?;

        let mtu = strempty(p);
        if !mtu.is_empty() {
            let mtu = parse_mtu(libc::AF_UNSPEC, mtu)
                .map_err(|e| log_debug_errno!(e, "Invalid MTU '{mtu}' for '{name}'"))?;
            self.netdev_acquire("bond", &name)?.mtu = mtu;
        }
        Ok(())
    }

    /// The names are separated by commas, and may be missing.
    fn for_each_slave(
        &mut self,
        mut p: Option<&str>,
        kind: &str,
        name: &str,
        enslave: impl Fn(&mut Network),
    ) -> Result {
        loop {
            let slave = extract_first_word(&mut p, Some(","), ExtractFlags::empty());
            let slave = slave.map_err(|e| {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Failed to parse slave interfaces for {kind} '{name}'"
                )
            })?;
            match slave {
                None => return Ok(()),
                Some(slave) if slave.is_empty() => {}
                Some(slave) => enslave(self.network_acquire(&slave)?),
            }
        }
    }

    /// `<interface>:<MAC>`
    fn parse_cmdline_ifname(&mut self, key: &str, value: &str) -> Result {
        let mut p = Some(value);
        let name = first_word(&mut p, key, value)?;
        let mac = strempty(p);
        if mac.is_empty() {
            log_debug!("Missing MAC address for '{name}'");
            return Err(Errno::EINVAL);
        }
        let mac = parse_hw_addr(mac).map_err(|e| {
            log_full_errno_field!(LOG_DEBUG, e, "Invalid MAC address '{mac}' for '{name}'")
        })?;
        self.link_new(Some(&name), mac)
            .map_err(|e| log_debug_errno!(e, "Failed to create link for '{name}'"))?;
        Ok(())
    }

    /// `policy1[,policy2,...][,<MAC>]`
    fn parse_cmdline_ifname_policy(&mut self, value: &str) -> Result {
        let mut mac = HwAddrData::default();
        let (mut policies, mut alt_policies) = (Vec::new(), Vec::new());
        let mut p = Some(value);
        loop {
            let word = extract_first_word(&mut p, Some(","), ExtractFlags::empty());
            let word = word.map_err(|e| {
                log_full_errno_field!(LOG_DEBUG, e, "Failed to parse ifname policy '{value}'")
            })?;
            let Some(word) = word else {
                break;
            };
            if NamePolicy::from_string(&word).is_none() {
                mac = parse_hw_addr(&word).map_err(|e| {
                    log_full_errno_field!(LOG_DEBUG, e, "Invalid MAC address '{word}'")
                })?;
                if hw_addr_is_null(&mac) {
                    log_debug!("MAC address is not set");
                    return Err(Errno::EINVAL);
                }
                let rest = strempty(p);
                if !rest.is_empty() {
                    log_debug!("Unexpected trailing string '{rest}' in ifname policy '{value}'");
                    return Err(Errno::EINVAL);
                }
                break;
            }
            if alternative_names_policy_from_string(&word).is_some() {
                alt_policies.push(word.clone());
            }
            policies.push(word);
        }
        if policies.is_empty() {
            log_debug!("No ifname policy specified");
            return Err(Errno::EINVAL);
        }

        let link = self
            .link_new(None, mac)
            .map_err(|e| log_debug_errno!(e, "Failed to create link"))?;
        link.policies = policies;
        link.alt_policies = alt_policies;
        Ok(())
    }

    pub fn parse_cmdline_item(&mut self, key: &str, value: Option<&str>) -> Result {
        const KEYS: [&str; 11] = [
            "ip",
            "rd.route",
            "nameserver",
            "rd.peerdns",
            "vlan",
            "bridge",
            "bond",
            "ifname",
            "net.ifname_policy",
            "rd.bootif",
            BOOTIF,
        ];
        let Some(known) = KEYS.into_iter().find(|k| proc_cmdline_key_streq(key, k)) else {
            return Ok(());
        };
        if known == "rd.peerdns" {
            return self.parse_cmdline_rd_peerdns(value);
        }
        if proc_cmdline_value_missing(key, value) {
            return Ok(());
        }
        let value = strempty(value);
        match known {
            "ip" => self.parse_cmdline_ip(value),
            "rd.route" => self.parse_cmdline_rd_route(key, value),
            "nameserver" => self.network_set_dns("", value),
            "vlan" => self.parse_cmdline_vlan(key, value),
            "bridge" => self.parse_cmdline_bridge(key, value),
            "bond" => self.parse_cmdline_bond(key, value),
            "ifname" => self.parse_cmdline_ifname(key, value),
            "net.ifname_policy" => self.parse_cmdline_ifname_policy(value),
            "rd.bootif" => {
                self.skip_bootif = !parse_optional_boolean(Some(value))?;
                Ok(())
            }
            _ => self.network_set_bootif_mac_address(value),
        }
    }

    /// The configuration of BOOTIF only makes sense if the option BOOTIF= says which interface it is.
    pub fn finalize_bootif(&mut self) {
        let Some(network) = self.networks_by_name.get(BOOTIF) else {
            return;
        };
        if !self.skip_bootif {
            if !hw_addr_is_null(&network.match_mac) {
                return;
            }
            log_debug!("Expected MAC address for BOOTIF, but BOOTIF= is unset.");
        }
        self.networks_by_name.shift_remove(BOOTIF);
    }

    /// If there are settings for certain interfaces, rd.route=, nameserver= and rd.peerdns= without one apply to all of these.
    pub fn merge_networks(&mut self) {
        if self.networks_by_name.len() <= 1 {
            return;
        }
        let Some(all) = self.networks_by_name.shift_remove("") else {
            return;
        };
        for network in self.networks_by_name.values_mut() {
            network.dhcp_use_dns = all.dhcp_use_dns;
            network.dns.extend(all.dns.iter().cloned());
            for route in &all.routes {
                network.routes.insert(0, route.clone());
            }
        }
    }
}

fn in_addr_family(a: IpAddr) -> i32 {
    match a {
        IpAddr::V4(_) => libc::AF_INET,
        IpAddr::V6(_) => libc::AF_INET6,
    }
}

fn first_word(p: &mut Option<&str>, key: &str, value: &str) -> Result<String> {
    mandatory(word(p)).map_err(|e| log_debug_errno!(e, "Failed to parse {key}={value}"))
}

fn parse_optional_boolean(value: Option<&str>) -> Result<bool> {
    value.map_or(Ok(true), |value| {
        parse_boolean(value)
            .map_err(|e| log_full_errno_field!(LOG_DEBUG, e, "Invalid boolean value '{value}'"))
    })
}

/// IPv6 addresses are in brackets. `None` at the end, an empty string if there is nothing up to the next colon.
fn extract_ip_address_str(family: i32, p: &mut Option<&str>) -> Result<Option<String>> {
    let s = strempty(*p);
    if s.is_empty() {
        *p = None;
        return Ok(None);
    }
    let Some(s) = s.strip_prefix('[') else {
        return word(p);
    };
    if family == libc::AF_INET {
        return Err(Errno::EINVAL);
    }
    let mut q = Some(s);
    let address = extract_first_word(&mut q, Some("]"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let rest = strempty(q);
    *p = if rest.is_empty() {
        q
    } else {
        Some(rest.strip_prefix(':').ok_or(Errno::EINVAL)?)
    };
    Ok(Some(address))
}

/// `None` if there is none. On failure `p` stays where it is.
fn extract_ip_address(family: i32, p: &mut Option<&str>) -> Result<Option<IpAddr>> {
    let mut q = *p;
    let address = match extract_ip_address_str(family, &mut q)? {
        Some(s) if !s.is_empty() => Some(in_addr_from_string(family, &s)?),
        _ => None,
    };
    *p = q;
    Ok(address)
}

fn extract_netmask_or_prefixlen(family: i32, p: &mut Option<&str>) -> Result<u8> {
    if family == libc::AF_INET {
        let mut q = *p;
        if let Ok(Some(IpAddr::V4(netmask))) = extract_ip_address(family, &mut q) {
            *p = q;
            return Ok(in4_addr_netmask_to_prefixlen(netmask));
        }
    }
    let mut q = *p;
    let prefixlen = match word(&mut q)? {
        Some(s) if !s.is_empty() => safe_atou8(&s)?,
        _ if family == libc::AF_INET6 => 128,
        _ => 32,
    };
    *p = q;
    Ok(prefixlen)
}

/// The four styles of dracut.cmdline(7): vlan0005, vlan5, eth0.0005 and eth0.5. There has to be something in front of the number.
fn extract_vlan_id(vlan_name: &str) -> Result<u16> {
    let i = vlan_name
        .rfind(|c: char| !c.is_ascii_digit())
        .filter(|i| *i > 0)
        .ok_or(Errno::EINVAL)?;
    let c = vlan_name[i..].chars().next().map_or(1, char::len_utf8);
    parse_vlanid(&vlan_name[i + c..])
}

/// `Name=value` if there is a value.
fn write_setting(f: &mut Formatter<'_>, name: &str, value: Option<impl Display>) -> fmt::Result {
    value.map_or(Ok(()), |value| writeln!(f, "{name}={value}"))
}

impl Display for Address {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let address = in_addr_prefix_to_string(self.address, self.prefixlen.into());
        write!(f, "\n[Address]\nAddress={address}\n")?;
        write_setting(f, "Peer", self.peer.map(in_addr_to_string))
    }
}

impl Display for Route {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("\n[Route]\n")?;
        let dest = self.dest.filter(|(d, _)| !in_addr_is_null(*d));
        let dest = dest.map(|(d, prefixlen)| in_addr_prefix_to_string(d, prefixlen.into()));
        write_setting(f, "Destination", dest)?;
        write_setting(f, "Gateway", self.gateway.map(in_addr_to_string))
    }
}

/// `network_dump()`
impl Display for Network {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("[Match]\n")?;
        match self.ifname.as_str() {
            // All physical interfaces.
            "" => f.write_str("Kind=!*\nType=!loopback\n")?,
            BOOTIF => writeln!(f, "MACAddress={}", hw_addr_to_string(&self.match_mac))?,
            ifname => writeln!(f, "Name={ifname}")?,
        }

        f.write_str("\n[Link]\n")?;
        let mac = (self.mac != ETHER_ADDR_NULL).then(|| ether_addr_to_string(&self.mac));
        write_setting(f, "MACAddress", mac)?;
        write_setting(f, "MTUBytes", (self.mtu > 0).then_some(self.mtu))?;

        f.write_str("\n[Network]\n")?;
        let t = self.dhcp_type;
        write_setting(f, "DHCP", t.map(DhcpType::networkd_dhcp))?;
        let link_local = t.and_then(DhcpType::networkd_link_local);
        write_setting(f, "LinkLocalAddressing", link_local)?;
        write_setting(f, "IPv6AcceptRA", t.and_then(DhcpType::networkd_ipv6ra))?;
        for dns in &self.dns {
            writeln!(f, "DNS={dns}")?;
        }
        for vlan in &self.vlan {
            writeln!(f, "VLAN={vlan}")?;
        }
        write_setting(f, "Bridge", self.bridge.as_ref())?;
        write_setting(f, "Bond", self.bond.as_ref())?;
        write_setting(f, "NTP", self.ntp.as_ref())?;

        f.write_str("\n[DHCP]\n")?;
        write_setting(f, "Hostname", self.hostname.as_ref())?;
        let use_dns = self.dhcp_use_dns.map(|b| if b { "yes" } else { "no" });
        write_setting(f, "UseDNS", use_dns)?;

        for address in &self.addresses {
            address.fmt(f)?;
        }
        for route in &self.routes {
            route.fmt(f)?;
        }
        Ok(())
    }
}

/// `netdev_dump()`
impl Display for NetDev {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "[NetDev]\nKind={}\nName={}\n", self.kind, self.ifname)?;
        write_setting(f, "MTUBytes", (self.mtu > 0).then_some(self.mtu))?;
        if self.kind == "vlan" {
            write!(f, "\n[VLAN]\nId={}\n", self.vlan_id)?;
        }
        Ok(())
    }
}

/// `link_dump()`
impl Display for Link {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("[Match]\n")?;
        if hw_addr_is_null(&self.mac) {
            f.write_str("OriginalName=*\n")?;
        } else {
            writeln!(f, "MACAddress={}", hw_addr_to_string(&self.mac))?;
        }

        f.write_str("\n[Link]\n")?;
        let non_empty = |s: String| (!s.is_empty()).then_some(s);
        write_setting(f, "Name", non_empty(self.ifname.clone()))?;
        write_setting(f, "NamePolicy", non_empty(self.policies.join(" ")))?;
        let alternative = non_empty(self.alt_policies.join(" "));
        write_setting(f, "AlternativeNamesPolicy", alternative)
    }
}

#[cfg(test)]
#[path = "tests/network_generator.rs"]
mod tests;
