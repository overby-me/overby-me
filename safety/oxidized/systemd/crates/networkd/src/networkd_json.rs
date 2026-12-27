//! What is known about links, addresses, routes and so on as JSON: for networkctl, and to remember across restarts where they are from.
//!
//! A function `X_append_json()` adds its field to the object that it gets, unless there is nothing to put into it.

use libsystemd_network::network_util::link_required_address_family_to_string;
use libsystemd_network::sd_dhcp_protocol::{
    SD_DHCP_OPTION_PRIVATE_BASE, SD_DHCP_OPTION_PRIVATE_LAST,
};
use libsystemd_network::sd_dns_resolver::dns_resolver_transports_to_strv;
use sd_basic::ether_addr_util::{ether_addr_is_null, hw_addr_is_null};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::in_addr_util::{
    InAddrPrefix, in_addr_family, in_addr_from_string_auto, in_addr_is_null, in_addr_to_string,
};
use sd_basic::ip_protocol_list::ip_protocol_to_name;
use sd_basic::socket_netlink::InAddrFull;
use sd_basic::strv::strv_split_full;
use sd_net_shared::netif_util::net_get_type_string;
use sd_net_shared::wifi_util::Nl80211Iftype;
use sd_netlink::linux::FIB_RULE_INVERT;
use sd_netlink::netlink_types_rtnl::RTAX_MTU;
use sd_varlink::json::{Builder, Value, byte_array};

use crate::forward::*;
use crate::networkd_address::{
    Address, address_flags_to_string, address_is_ready, log_address_debug,
};
use crate::networkd_dhcp_common::link_get_captive_portal;
use crate::networkd_dns::{UseDomains, link_get_use_dnr, link_get_use_dns, link_get_use_domains};
use crate::networkd_link::{kernel_operstate_to_string, link_flags_to_string};
use crate::networkd_neighbor::Neighbor;
use crate::networkd_nexthop::{NextHop, log_nexthop_debug};
use crate::networkd_ntp::link_get_use_ntp;
use crate::networkd_route::{Route, log_route_debug};
use crate::networkd_route_metric::route_metric_get;
use crate::networkd_route_util::{
    manager_get_route_table_to_string, route_flags_to_string, route_protocol_to_string,
    route_scope_to_string, route_type_to_string,
};
use crate::networkd_routing_policy_rule::{RoutingPolicyRule, fr_act_type_to_string};
use crate::networkd_speed_meter::link_get_bit_rates;
use crate::networkd_util::network_config_state_to_string;
use crate::networkd_wwan::link_get_bearer;
use crate::prelude::*;

const UID_INVALID: u32 = u32::MAX;

/// An address as C's in_addr_union has it: of `family`, whatever it was before.
fn in_family(family: i32, a: IpAddr) -> IpAddr {
    match (family, a) {
        (AF_INET6, IpAddr::V4(a)) => {
            let [a, b, c, d] = a.octets();
            Ipv6Addr::from([a, b, c, d, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).into()
        }
        (AF_INET, IpAddr::V6(a)) => {
            let [a, b, c, d, ..] = a.octets();
            Ipv4Addr::new(a, b, c, d).into()
        }
        (_, a) => a,
    }
}

fn octets(a: IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// The pairs that are about addresses.
trait AddressPairs: Sized {
    fn in_addr(self, name: &str, a: impl Into<IpAddr>) -> Self;
    /// As a string, too, which comes first.
    fn in_addr_with_string(self, name: &str, a: impl Into<IpAddr>) -> Self;
    /// Leaves out null addresses.
    fn in_addr_with_string_non_null(self, name: &str, family: i32, a: Option<IpAddr>) -> Self;
    fn hw_addr_non_null(self, name: &str, a: &HwAddrData) -> Self;
}

fn non_null(family: i32, a: Option<IpAddr>) -> Option<IpAddr> {
    a.filter(|_| family != AF_UNSPEC)
        .map(|a| in_family(family, a))
        .filter(|a| !in_addr_is_null(*a))
}

impl AddressPairs for Builder {
    fn in_addr(self, name: &str, a: impl Into<IpAddr>) -> Self {
        self.byte_array(name, &octets(a.into()))
    }

    fn in_addr_with_string(self, name: &str, a: impl Into<IpAddr>) -> Self {
        let a = a.into();
        self.string(&format!("{name}String"), in_addr_to_string(a).as_str())
            .in_addr(name, a)
    }

    fn in_addr_with_string_non_null(self, name: &str, family: i32, a: Option<IpAddr>) -> Self {
        match non_null(family, a) {
            Some(a) => self.in_addr_with_string(name, a),
            None => self,
        }
    }

    fn hw_addr_non_null(self, name: &str, a: &HwAddrData) -> Self {
        if hw_addr_is_null(a) {
            self
        } else {
            self.byte_array(name, a.bytes())
        }
    }
}

/// What C has as NULL if there is no flag.
fn or_null(s: &str) -> Option<&str> {
    Some(s).filter(|s| !s.is_empty())
}

fn address_build_json(address: &Address, serializing: bool) -> Value {
    let family = address.family;
    let v = Builder::new()
        .integer("Family", family)
        .in_addr_with_string("Address", address.in_addr)
        .in_addr_with_string_non_null("Peer", family, address.in_addr_peer.get())
        .unsigned("PrefixLength", address.prefixlen.get())
        .string("ConfigSource", address.source.get().as_str())
        .in_addr_with_string_non_null("ConfigProvider", family, address.provider.get());
    if serializing {
        return v.build();
    }

    let flags = address.flags.get();
    let preferred = address.lifetime_preferred_usec.get();
    let valid = address.lifetime_valid_usec.get();
    v.in_addr_with_string_non_null("Broadcast", AF_INET, Some(address.broadcast.get().into()))
        .unsigned("Scope", address.scope.get())
        .string(
            "ScopeString",
            route_scope_to_string(address.scope.get()).as_str(),
        )
        .unsigned("Flags", flags)
        .string(
            "FlagsString",
            or_null(&address_flags_to_string(flags, family)),
        )
        .string_non_empty("Label", address.label.borrow().as_deref())
        // The fields in Usec are for compatibility.
        .finite_usec("PreferredLifetimeUSec", preferred)
        .finite_usec("PreferredLifetimeUsec", preferred)
        .finite_usec("ValidLifetimeUSec", valid)
        .finite_usec("ValidLifetimeUsec", valid)
        .string(
            "ConfigState",
            or_null(&network_config_state_to_string(address.state.get())),
        )
        .build()
}

pub fn addresses_append_json(link: &Link, serializing: bool, v: Builder) -> Builder {
    let mut array = Vec::new();
    for address in link.addresses() {
        if serializing {
            if address.source.get() == NetworkConfigSource::Foreign
                || !address_is_ready(link, &address)
            {
                continue;
            }
            log_address_debug(&address, "Serializing", link);
        }
        array.push(address_build_json(&address, serializing));
    }
    v.non_empty("Addresses", array)
}

fn neighbor_build_json(n: &Neighbor) -> Value {
    let v = match n.dst_addr {
        Some(a) => Builder::new()
            .integer("Family", in_addr_family(a))
            .in_addr_with_string("Destination", a),
        None => Builder::new().integer("Family", AF_UNSPEC),
    };
    v.byte_array("LinkLayerAddress", n.ll_addr.borrow().bytes())
        .string("ConfigSource", n.source.get().as_str())
        .string(
            "ConfigState",
            or_null(&network_config_state_to_string(n.state.get())),
        )
        .build()
}

fn neighbors_append_json(link: &Link, v: Builder) -> Builder {
    v.non_empty(
        "Neighbors",
        link.neighbors()
            .iter()
            .map(|n| neighbor_build_json(n))
            .collect::<Vec<_>>(),
    )
}

fn nexthop_build_json(n: &NextHop, serializing: bool) -> Value {
    let v = Builder::new()
        .unsigned("ID", n.id)
        .integer("Family", n.family)
        .string("ConfigSource", n.source.get().as_str())
        .in_addr_with_string_non_null("ConfigProvider", n.family, n.provider.get());
    if serializing {
        return v.build();
    }

    let group: Vec<Value> = n
        .group
        .iter()
        .map(|(id, weight)| {
            Builder::new()
                .unsigned("ID", *id)
                .unsigned("Weight", u64::from(*weight) + 1)
                .build()
        })
        .collect();
    v.in_addr_with_string_non_null("Gateway", n.family, n.gw)
        .unsigned("Flags", n.flags)
        .string("FlagsString", route_flags_to_string(n.flags).as_str())
        .unsigned("Protocol", n.protocol)
        .string(
            "ProtocolString",
            route_protocol_to_string(n.protocol).as_str(),
        )
        .boolean("Blackhole", n.blackhole)
        .non_empty("Group", group)
        .string(
            "ConfigState",
            or_null(&network_config_state_to_string(n.state.get())),
        )
        .build()
}

/// Which nexthops and routes are meant.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// Those that belong to an interface, or with 0 those that belong to none.
    Interface(i32),
    /// All that are ours.
    Serializing,
}

pub fn nexthops_append_json(m: &Manager, selection: Selection, v: Builder) -> Builder {
    let mut array = Vec::new();
    for nexthop in m.nexthops() {
        match selection {
            Selection::Interface(ifindex) if nexthop.ifindex != ifindex => continue,
            Selection::Interface(_) => {}
            Selection::Serializing => {
                if nexthop.source.get() == NetworkConfigSource::Foreign || !nexthop.exists() {
                    continue;
                }
                log_nexthop_debug(&nexthop, "Serializing", m);
            }
        }
        array.push(nexthop_build_json(
            &nexthop,
            selection == Selection::Serializing,
        ));
    }
    v.non_empty("NextHops", array)
}

fn route_build_json(m: &Manager, route: &Route, serializing: bool) -> Value {
    let family = route.family;
    let v = Builder::new()
        .integer("Family", family)
        .in_addr_with_string("Destination", in_family(family, route.dst))
        .unsigned("DestinationPrefixLength", route.dst_prefixlen)
        .in_addr_with_string_non_null("Gateway", route.nexthop.family, route.nexthop.gw)
        .in_addr_with_string_non_null(
            "Source",
            family,
            (route.src_prefixlen > 0).then_some(route.src),
        )
        .unsigned_non_zero("SourcePrefixLength", route.src_prefixlen)
        .in_addr_with_string_non_null("PreferredSource", family, Some(route.prefsrc))
        .unsigned("TOS", route.tos)
        .unsigned("Scope", route.scope)
        .unsigned("Protocol", route.protocol)
        .unsigned("Type", route.route_type)
        .unsigned("Priority", route.priority)
        .unsigned("Table", route.table)
        .unsigned("Flags", route.flags)
        .unsigned_non_zero("NextHopID", route.nexthop_id)
        .string("ConfigSource", route.source.get().as_str())
        .in_addr_with_string_non_null("ConfigProvider", family, route.provider.get());
    let metric = route.metric.borrow();
    if serializing {
        let metrics: Vec<u8> = metric
            .metrics
            .iter()
            .flat_map(|m| m.to_ne_bytes())
            .collect();
        return v
            .integer("InterfaceIndex", route.nexthop.ifindex)
            .byte_array_non_empty("Metrics", &metrics)
            .string_non_empty(
                "TCPCongestionControlAlgorithm",
                metric.tcp_congestion_control_algo.as_deref(),
            )
            .build();
    }

    v.string("ScopeString", route_scope_to_string(route.scope).as_str())
        .string(
            "ProtocolString",
            route_protocol_to_string(route.protocol).as_str(),
        )
        .string("TypeString", route_type_to_string(route.route_type))
        .string(
            "TableString",
            manager_get_route_table_to_string(m, route.table, false).as_str(),
        )
        .unsigned_non_zero("MTU", route_metric_get(&metric, RTAX_MTU))
        .unsigned("Preference", route.pref)
        .string("FlagsString", route_flags_to_string(route.flags).as_str())
        .finite_usec("LifetimeUSec", route.lifetime_usec.get())
        .string(
            "ConfigState",
            or_null(&network_config_state_to_string(route.state.get())),
        )
        .build()
}

pub fn routes_append_json(m: &Manager, selection: Selection, v: Builder) -> Builder {
    let mut array = Vec::new();
    for route in m.routes() {
        match selection {
            Selection::Interface(ifindex) if route.nexthop.ifindex != ifindex => continue,
            Selection::Interface(_) => {}
            Selection::Serializing => {
                if route.source.get() == NetworkConfigSource::Foreign || !route.exists() {
                    continue;
                }
                log_route_debug(&route, "Serializing", m);
            }
        }
        array.push(route_build_json(
            m,
            &route,
            selection == Selection::Serializing,
        ));
    }
    v.non_empty("Routes", array)
}

fn routing_policy_rule_build_json(m: &Manager, rule: &RoutingPolicyRule) -> Value {
    let family = rule.family;
    let pair = |start: u32, end: u32| Value::from(vec![start, end]);
    let prefix = |v: Builder, name: &str, p: Option<InAddrPrefix>| match p
        .filter(|p| !in_addr_is_null(p.address))
    {
        Some(p) => v
            .in_addr_with_string(name, p.address)
            .unsigned(&format!("{name}Length"), p.prefixlen),
        None => v,
    };
    let v = Builder::new().integer("Family", family);
    let v = prefix(v, "FromPrefix", rule.from);
    let v = prefix(v, "ToPrefix", rule.to);
    v.unsigned("Protocol", rule.protocol)
        .string(
            "ProtocolString",
            route_protocol_to_string(rule.protocol).as_str(),
        )
        .unsigned("TOS", rule.tos)
        .unsigned("Type", rule.action)
        .string("TypeString", fr_act_type_to_string(rule.action.into()))
        .unsigned("IPProtocol", rule.ipproto)
        .string("IPProtocolString", ip_protocol_to_name(rule.ipproto.into()))
        .unsigned("Priority", rule.priority)
        .unsigned("FirewallMark", rule.fwmark)
        .unsigned("FirewallMask", rule.fwmask)
        .unsigned_non_zero("Table", rule.table)
        .string_non_empty(
            "TableString",
            manager_get_route_table_to_string(m, rule.table, false).as_str(),
        )
        .boolean("Invert", rule.flags.get() & FIB_RULE_INVERT != 0)
        .integer_non_negative("SuppressPrefixLength", rule.suppress_prefixlen)
        .integer_non_negative("SuppressInterfaceGroup", rule.suppress_ifgroup)
        .pair_condition(
            rule.sport.start != 0 || rule.sport.end != 0,
            "SourcePort",
            pair(rule.sport.start.into(), rule.sport.end.into()),
        )
        .pair_condition(
            rule.dport.start != 0 || rule.dport.end != 0,
            "DestinationPort",
            pair(rule.dport.start.into(), rule.dport.end.into()),
        )
        .pair_condition(
            rule.uid_range.start != UID_INVALID && rule.uid_range.end != UID_INVALID,
            "User",
            pair(rule.uid_range.start, rule.uid_range.end),
        )
        .string_non_empty("IncomingInterface", rule.iif.as_deref())
        .string_non_empty("OutgoingInterface", rule.oif.as_deref())
        .string("ConfigSource", rule.source.get().as_str())
        .string(
            "ConfigState",
            or_null(&network_config_state_to_string(rule.state.get())),
        )
        .build()
}

fn network_append_json(network: &Network, v: Builder) -> Builder {
    let v = v
        .string("NetworkFile", network.filename.as_str())
        .strv("NetworkFileDropins", &network.dropins)
        .boolean(
            "RequiredForOnline",
            network.required_for_online == Some(true),
        );
    let v = match network.required_operstate_for_online {
        Some(range) => v.strv(
            "RequiredOperationalStateForOnline",
            [range.min.as_str(), range.max.as_str()],
        ),
        None => v,
    };
    let family = network.required_family_for_online.unwrap_or_default();
    v.string(
        "RequiredFamilyForOnline",
        link_required_address_family_to_string(family),
    )
    .string(
        "ActivationPolicy",
        network.activation_policy.map(|p| p.as_str()),
    )
}

fn device_append_json(device: &sd_device::Device, v: Builder) -> Result<Builder> {
    let property = |key: &str| device.property_value(key).ok();
    let dropins = match property("ID_NET_LINK_FILE_DROPINS") {
        Some(joined) => strv_split_full(&joined, Some(":"), ExtractFlags::CUNESCAPE)?,
        None => Vec::new(),
    };
    Ok(
        v.string_non_empty("LinkFile", property("ID_NET_LINK_FILE").as_deref())
            .strv_non_empty("LinkFileDropins", dropins)
            .string_non_empty("Path", property("ID_PATH").as_deref())
            .string_non_empty("Vendor", device.vendor_string().ok().as_deref())
            .string_non_empty("Model", device.model_string().ok().as_deref()),
    )
}

/// The lease with the address of its server, if it is `wanted`.
fn dhcp4_lease(link: &Link, wanted: bool) -> Result<Option<(Rc<DhcpLease>, IpAddr)>> {
    match link.dhcp_lease.borrow().as_ref().filter(|_| wanted) {
        Some(lease) => Ok(Some((
            Rc::clone(lease),
            lease.get_server_identifier()?.into(),
        ))),
        None => Ok(None),
    }
}

fn dhcp6_lease(link: &Link, wanted: bool) -> Option<(Rc<Dhcp6Lease>, IpAddr)> {
    let lease = link.dhcp6_lease.borrow();
    lease
        .as_ref()
        .filter(|_| wanted)
        .map(|l| (Rc::clone(l), l.get_server_address().into()))
}

/// The last pairs of what comes from a server, or not. The provider is of the family of what it provides.
fn with_source(v: Builder, source: NetworkConfigSource, provider: Option<IpAddr>) -> Value {
    let family = provider.map_or(AF_UNSPEC, in_addr_family);
    v.string("ConfigSource", source.as_str())
        .in_addr_with_string_non_null("ConfigProvider", family, provider)
        .build()
}

fn dns_append_json(m: &Manager, link: &Link, network: &Network, v: Builder) -> Result<Builder> {
    use NetworkConfigSource::*;

    let mut array = Vec::new();
    let mut append = |a: &InAddrFull, source, provider| {
        if a.ifindex != 0 && a.ifindex != link.ifindex {
            return;
        }
        let v = Builder::new()
            .integer("Family", in_addr_family(a.address))
            .in_addr_with_string("Address", a.address)
            .unsigned_non_zero("Port", a.port)
            .integer_non_zero("InterfaceIndex", a.ifindex)
            .string_non_empty("ServerName", a.server_name.as_deref());
        array.push(with_source(v, source, provider));
    };
    let plain = |a: IpAddr| InAddrFull {
        address: a,
        port: 0,
        ifindex: 0,
        server_name: None,
    };

    if let Some(dns) = &link.dns_settings.borrow().dns {
        dns.iter().for_each(|a| append(a, Runtime, None));
    } else {
        network
            .dns_settings
            .dns
            .iter()
            .for_each(|a| append(a, Static, None));
        if let Some(bearer) = link_get_bearer(m, link) {
            bearer
                .dns
                .borrow()
                .iter()
                .for_each(|a| append(a, ModemManager, None));
        }
        if let Some((lease, server)) = dhcp4_lease(link, link_get_use_dns(link, Dhcp4))? {
            for a in lease.get_dns().unwrap_or_default() {
                append(&plain((*a).into()), Dhcp4, Some(server));
            }
        }
        if let Some((lease, server)) = dhcp6_lease(link, link_get_use_dns(link, Dhcp6)) {
            for a in lease.get_dns().unwrap_or_default() {
                append(&plain((*a).into()), Dhcp6, Some(server));
            }
        }
        if link_get_use_dns(link, NDisc) {
            for a in &*link.ndisc_rdnss.borrow() {
                append(&plain(a.data.into()), NDisc, Some(a.router.into()));
            }
        }
    }
    Ok(v.non_empty("DNS", array))
}

fn dnr_append_json(link: &Link, v: Builder) -> Result<Builder> {
    use NetworkConfigSource::*;

    let mut array = Vec::new();
    let mut append = |res: &DnsResolver, source: NetworkConfigSource, provider: IpAddr| {
        let addresses: Vec<Value> = res.addrs.iter().map(|a| byte_array(&octets(*a))).collect();
        let v = Builder::new()
            .integer("Family", res.family)
            .integer("Priority", res.priority)
            .non_empty("Addresses", addresses)
            .unsigned_non_zero("Port", res.port)
            .string_non_empty("ServerName", res.auth_name.as_deref())
            .string_non_empty("DoHPath", res.dohpath.as_deref())
            .strv_non_empty(
                "Transports",
                dns_resolver_transports_to_strv(res.transports),
            )
            .string("ConfigSource", source.as_str());
        let v = match non_null(res.family, Some(provider)) {
            Some(a) => v.in_addr("ConfigProvider", a),
            None => v,
        };
        array.push(v.build());
    };

    if let Some((lease, server)) = dhcp4_lease(link, link_get_use_dnr(link, Dhcp4))? {
        lease
            .get_dnr()
            .unwrap_or_default()
            .iter()
            .for_each(|res| append(res, Dhcp4, server));
    }
    if let Some((lease, server)) = dhcp6_lease(link, link_get_use_dnr(link, Dhcp6)) {
        lease
            .get_dnr()
            .unwrap_or_default()
            .iter()
            .for_each(|res| append(res, Dhcp6, server));
    }
    if link_get_use_dnr(link, NDisc) {
        link.ndisc_dnr
            .borrow()
            .iter()
            .for_each(|a| append(&a.data, NDisc, a.router.into()));
    }
    Ok(v.non_empty("DNR", array))
}

fn server_build_json_addr(
    a: IpAddr,
    source: NetworkConfigSource,
    provider: Option<IpAddr>,
) -> Value {
    let v = Builder::new()
        .integer("Family", in_addr_family(a))
        .in_addr("Address", a)
        .string("AddressString", in_addr_to_string(a).as_str());
    with_source(v, source, provider)
}

fn server_build_json_fqdn(
    fqdn: &str,
    source: NetworkConfigSource,
    provider: Option<IpAddr>,
) -> Value {
    with_source(Builder::new().string("Server", fqdn), source, provider)
}

fn server_build_json_string(s: &str, source: NetworkConfigSource) -> Value {
    match in_addr_from_string_auto(s) {
        Ok(a) => server_build_json_addr(a, source, None),
        Err(_) => server_build_json_fqdn(s, source, None),
    }
}

fn ntp_append_json(link: &Link, network: &Network, v: Builder) -> Result<Builder> {
    use NetworkConfigSource::*;

    let runtime = link.ntp.borrow().clone();
    // Also those of the .network file are called that, as upstream does.
    let servers = runtime.as_ref().unwrap_or(&network.ntp);
    let mut array: Vec<Value> = servers
        .iter()
        .map(|s| server_build_json_string(s, Runtime))
        .collect();
    if runtime.is_none() {
        if let Some((lease, server)) = dhcp4_lease(link, link_get_use_ntp(link, Dhcp4))? {
            let ntp = lease.get_ntp().unwrap_or_default();
            array.extend(
                ntp.iter()
                    .map(|a| server_build_json_addr((*a).into(), Dhcp4, Some(server))),
            );
        }
        if let Some((lease, server)) = dhcp6_lease(link, link_get_use_ntp(link, Dhcp6)) {
            let ntp = lease.get_ntp_addrs().unwrap_or_default();
            array.extend(
                ntp.iter()
                    .map(|a| server_build_json_addr((*a).into(), Dhcp6, Some(server))),
            );
            let ntp = lease.get_ntp_fqdn().unwrap_or_default();
            array.extend(
                ntp.iter()
                    .map(|s| server_build_json_fqdn(s, Dhcp6, Some(server))),
            );
        }
    }
    Ok(v.non_empty("NTP", array))
}

fn domain_build_json(domain: &str, source: NetworkConfigSource, provider: Option<IpAddr>) -> Value {
    with_source(Builder::new().string("Domain", domain), source, provider)
}

fn sip_append_json(link: &Link, network: &Network, v: Builder) -> Result<Builder> {
    use NetworkConfigSource::*;

    let mut array = Vec::new();
    if let Some((lease, server)) = dhcp4_lease(link, network.dhcp_use_sip)? {
        let sip = lease.get_sip().unwrap_or_default();
        array.extend(
            sip.iter()
                .map(|a| server_build_json_addr((*a).into(), Dhcp4, Some(server))),
        );
    }
    if let Some((lease, server)) = dhcp6_lease(link, network.dhcp6_use_sip) {
        let sip = lease.get_sip_addrs().unwrap_or_default();
        array.extend(
            sip.iter()
                .map(|a| server_build_json_addr((*a).into(), Dhcp6, Some(server))),
        );
        let domains = lease.get_sip_domains().unwrap_or_default();
        array.extend(
            domains
                .iter()
                .map(|d| domain_build_json(d, Dhcp6, Some(server))),
        );
    }
    Ok(v.non_empty("SIP", array))
}

fn domains_append_json(
    m: &Manager,
    link: &Link,
    network: &Network,
    is_route: bool,
    v: Builder,
) -> Result<Builder> {
    use NetworkConfigSource::*;

    let settings = link.dns_settings.borrow();
    let (name, runtime, configured, use_domains) = if is_route {
        (
            "RouteDomains",
            &settings.route_domains,
            &network.dns_settings.route_domains,
            UseDomains::Route,
        )
    } else {
        (
            "SearchDomains",
            &settings.search_domains,
            &network.dns_settings.search_domains,
            UseDomains::Yes,
        )
    };
    if let Some(domains) = runtime {
        return Ok(v.non_empty(
            name,
            domains
                .iter()
                .map(|d| domain_build_json(d, Runtime, None))
                .collect::<Vec<_>>(),
        ));
    }

    let mut array: Vec<Value> = configured
        .iter()
        .map(|d| domain_build_json(d, Static, None))
        .collect();
    if let Some((lease, server)) =
        dhcp4_lease(link, link_get_use_domains(m, link, Dhcp4) == use_domains)?
    {
        let domainname = lease.get_domainname().ok();
        let domains = lease.get_search_domains().unwrap_or_default();
        let domains = domainname
            .into_iter()
            .chain(domains.iter().map(String::as_str));
        array.extend(domains.map(|d| domain_build_json(d, Dhcp4, Some(server))));
    }
    if let Some((lease, server)) =
        dhcp6_lease(link, link_get_use_domains(m, link, Dhcp6) == use_domains)
    {
        let domains = lease.get_domains().unwrap_or_default();
        array.extend(
            domains
                .iter()
                .map(|d| domain_build_json(d, Dhcp6, Some(server))),
        );
    }
    if link_get_use_domains(m, link, NDisc) == use_domains {
        let domains = link.ndisc_dnssl.borrow();
        array.extend(
            domains
                .iter()
                .map(|a| domain_build_json(&a.data, NDisc, Some(a.router.into()))),
        );
    }
    Ok(v.non_empty(name, array))
}

/// What was set at runtime, or else in the .network file, with where it is from.
fn runtime_or_static<T>(runtime: Option<T>, configured: Option<T>) -> Option<(T, &'static str)> {
    match runtime {
        Some(x) => Some((x, NetworkConfigSource::Runtime.as_str())),
        None => configured.map(|x| (x, NetworkConfigSource::Static.as_str())),
    }
}

fn ntas_append_json(link: &Link, network: &Network, v: Builder) -> Builder {
    let settings = link.dns_settings.borrow();
    let configured = &network.dns_settings.dnssec_negative_trust_anchors;
    let ntas = runtime_or_static(
        settings.dnssec_negative_trust_anchors.as_ref(),
        Some(configured),
    );
    let array: Vec<Value> = ntas
        .into_iter()
        .flat_map(|(ntas, source)| ntas.iter().map(move |nta| (nta, source)))
        .map(|(nta, source)| {
            Builder::new()
                .string("DNSSECNegativeTrustAnchor", &**nta)
                .string("ConfigSource", source)
                .build()
        })
        .collect();
    v.non_empty("DNSSECNegativeTrustAnchors", array)
}

fn dns_misc_append_json(link: &Link, network: &Network, v: Builder) -> Builder {
    let (l, n) = (link.dns_settings.borrow(), &network.dns_settings);
    let name = |x: Option<ResolveSupport>| x.map(|x| Value::from(x.as_str()));
    let tls = |x: Option<DnsOverTlsMode>| x.map(|x| Value::from(x.as_str()));
    let array: Vec<Value> = [
        ("LLMNR", runtime_or_static(name(l.llmnr), name(n.llmnr))),
        ("MDNS", runtime_or_static(name(l.mdns), name(n.mdns))),
        (
            "DNSDefaultRoute",
            runtime_or_static(
                l.dns_default_route.map(Value::from),
                n.dns_default_route.map(Value::from),
            ),
        ),
        (
            "DNSOverTLS",
            runtime_or_static(tls(l.dns_over_tls_mode), tls(n.dns_over_tls_mode)),
        ),
    ]
    .into_iter()
    .filter_map(|(name, setting)| {
        let (value, source) = setting?;
        Some(
            Builder::new()
                .pair(name, value)
                .string("ConfigSource", source)
                .build(),
        )
    })
    .collect();
    v.non_empty("DNSSettings", array)
}

fn captive_portal_append_json(link: &Link, v: Builder) -> Result<Builder> {
    Ok(match link_get_captive_portal(link)? {
        Some(captive_portal) => v.string("CaptivePortal", captive_portal.as_str()),
        None => v,
    })
}

fn pref64_append_json(link: &Link, network: &Network, v: Builder) -> Builder {
    if !network.ndisc_use_pref64 {
        return v;
    }
    let array: Vec<Value> = link
        .ndisc_pref64
        .borrow()
        .iter()
        .map(|i| {
            let (prefix_len, prefix) = i.data;
            Builder::new()
                .in_addr_with_string("Prefix", prefix)
                .unsigned("PrefixLength", prefix_len)
                .finite_usec("LifetimeUSec", i.lifetime_usec)
                .in_addr_with_string_non_null("ConfigProvider", AF_INET6, Some(i.router.into()))
                .build()
        })
        .collect();
    v.non_empty("NDisc", Builder::new().non_empty("PREF64", array))
}

fn dhcp_server_append_json(m: &Manager, link: &Link, v: Builder) -> Result<Builder> {
    let Some(server) = link.dhcp_server.borrow().clone() else {
        return Ok(v);
    };
    let mut w = Builder::new()
        .unsigned("PoolOffset", server.pool_offset())
        .unsigned("PoolSize", server.pool_size())
        .build();
    server.bound_leases_append_json(&m.daemon.event, &mut w)?;
    server.static_leases_append_json(&mut w)?;
    Ok(v.pair("DHCPServer", w))
}

/// C's ENODATA is no error here, the time is left out then.
fn optional_usec(usec: Result<Usec>) -> Result<Usec> {
    match usec {
        Err(Errno::ENODATA) => Ok(USEC_INFINITY),
        usec => usec,
    }
}

fn dhcp6_client_lease_append_json(lease: &Dhcp6Lease, v: Builder) -> Result<Builder> {
    let ts = optional_usec(lease.get_timestamp(libc::CLOCK_BOOTTIME))?;
    let t1 = optional_usec(lease.get_t1_timestamp(libc::CLOCK_BOOTTIME))?;
    let t2 = optional_usec(lease.get_t2_timestamp(libc::CLOCK_BOOTTIME))?;
    let w = Builder::new()
        .finite_usec("Timeout1USec", t1)
        .finite_usec("Timeout2USec", t2)
        .finite_usec("LeaseTimestampUSec", ts);
    Ok(v.pair("Lease", w))
}

/// The string is left out for a null address.
fn prefix_build_json(prefix: Ipv6Addr, prefix_len: u8) -> Builder {
    let v = Builder::new().in_addr("Prefix", prefix);
    let v = if prefix.is_unspecified() {
        v
    } else {
        v.string("PrefixString", in_addr_to_string(prefix.into()).as_str())
    };
    v.unsigned("PrefixLength", prefix_len)
}

fn dhcp6_client_pd_append_json(lease: &Dhcp6Lease, v: Builder) -> Result<Builder> {
    let mut array = Vec::new();
    for prefix in lease.pd_prefixes() {
        let (preferred, valid) = lease.get_lifetime_timestamp(prefix, libc::CLOCK_BOOTTIME)?;
        let w = prefix_build_json(prefix.address, prefix.prefixlen)
            .finite_usec("PreferredLifetimeUSec", preferred)
            .finite_usec("ValidLifetimeUSec", valid);
        array.push(w.build());
    }
    Ok(v.non_empty("Prefixes", array))
}

fn dhcp6_client_vendor_options_append_json(lease: &Dhcp6Lease, v: Builder) -> Builder {
    let options = lease.get_vendor_options().unwrap_or_default();
    let array: Vec<Value> = options
        .iter()
        .map(|option| {
            Builder::new()
                .unsigned("EnterpriseId", option.enterprise_identifier)
                .unsigned("SubOptionCode", option.option)
                .hex("SubOptionData", &option.data)
                .build()
        })
        .collect();
    v.non_empty("VendorSpecificOptions", array)
}

fn dhcp6_client_append_json(link: &Link, network: Option<&Network>, v: Builder) -> Result<Builder> {
    let Some(client) = link.dhcp6_client.borrow().clone() else {
        return Ok(v);
    };
    let mut w = Builder::new();
    if let Some(lease) = link.dhcp6_lease.borrow().clone() {
        w = dhcp6_client_lease_append_json(&lease, w)?;
        if network.is_some_and(|n| n.dhcp6_use_pd_prefix) {
            w = dhcp6_client_pd_append_json(&lease, w)?;
        }
        w = dhcp6_client_vendor_options_append_json(&lease, w);
    }
    if let Ok(duid) = client.get_duid()
        && let Ok(data) = duid.get_raw()
    {
        w = w.byte_array("DUID", data);
    }
    Ok(v.non_empty("DHCPv6Client", w))
}

fn dhcp_client_lease_append_json(lease: &DhcpLease, v: Builder) -> Result<Builder> {
    let ts = optional_usec(lease.get_timestamp(libc::CLOCK_BOOTTIME))?;
    let t1 = optional_usec(lease.get_t1_timestamp(libc::CLOCK_BOOTTIME))?;
    let t2 = optional_usec(lease.get_t2_timestamp(libc::CLOCK_BOOTTIME))?;
    let w = Builder::new()
        .finite_usec("LeaseTimestampUSec", ts)
        .finite_usec("Timeout1USec", t1)
        .finite_usec("Timeout2USec", t2)
        .string_non_empty("Hostname", lease.get_hostname().ok())
        .non_null("Message", lease.message.build_json());
    Ok(v.pair("Lease", w))
}

fn dhcp_client_pd_append_json(lease: &DhcpLease, v: Builder) -> Builder {
    let Ok(sixrd) = lease.get_6rd() else { return v };
    let addresses: Vec<Value> = sixrd
        .br_addresses
        .iter()
        .map(|a| byte_array(&a.octets()))
        .collect();
    let w = prefix_build_json(sixrd.prefix, sixrd.prefixlen)
        .unsigned("IPv4MaskLength", sixrd.ipv4masklen)
        .non_empty("BorderRouters", addresses);
    v.pair("6rdPrefix", w)
}

fn dhcp_client_private_options_append_json(lease: &DhcpLease, v: Builder) -> Result<Builder> {
    let mut array = Vec::new();
    for i in SD_DHCP_OPTION_PRIVATE_BASE..=SD_DHCP_OPTION_PRIVATE_LAST {
        match lease.message.get_option_alloc(i) {
            Ok(data) => array.push(
                Builder::new()
                    .unsigned("Option", i)
                    .hex("PrivateOptionData", &data)
                    .build(),
            ),
            Err(Errno::ENODATA) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(v.non_empty("PrivateOptions", array))
}

fn dhcp_client_append_json(link: &Link, network: Option<&Network>, v: Builder) -> Result<Builder> {
    let Some(client) = link.dhcp_client.borrow().clone() else {
        return Ok(v);
    };
    let mut w = Builder::new();
    if let Some(lease) = link.dhcp_lease.borrow().clone() {
        w = dhcp_client_lease_append_json(&lease, w)?;
        if network.is_some_and(|n| n.dhcp_use_6rd) {
            w = dhcp_client_pd_append_json(&lease, w);
        }
        w = dhcp_client_private_options_append_json(&lease, w)?;
    }
    if let Ok(client_id) = client.get_client_id()
        && let Ok(data) = client_id.get_raw()
    {
        w = w.byte_array("ClientIdentifier", data);
    }
    Ok(v.non_empty("DHCPv4Client", w))
}

pub fn link_build_json(m: &Manager, link: &Link) -> Result<Value> {
    let wlan_iftype = link.wlan_iftype.get();
    let is_wlan = wlan_iftype != Nl80211Iftype::Unspecified;
    let ssid = link.ssid.borrow().clone();
    let bssid = link.bssid.get();
    let dev = link.dev.borrow().clone();

    let v = Builder::new()
        .integer("Index", link.ifindex)
        .string("Name", &*link.ifname())
        .strv_non_empty("AlternativeNames", &*link.alternative_names.borrow());
    let v = v
        .pair_condition(
            link.master_ifindex.get() > 0,
            "MasterInterfaceIndex",
            link.master_ifindex.get(),
        )
        .string_non_empty("Kind", link.kind.as_deref())
        .string(
            "Type",
            net_get_type_string(dev.as_ref(), link.iftype).as_deref(),
        )
        .string_non_empty("Driver", link.driver.borrow().as_deref())
        .unsigned("Flags", link.flags.get())
        .string(
            "FlagsString",
            or_null(&link_flags_to_string(link.flags.get())),
        )
        .unsigned("KernelOperationalState", link.kernel_operstate.get())
        .string(
            "KernelOperationalStateString",
            kernel_operstate_to_string(link.kernel_operstate.get().into()),
        )
        .unsigned("MTU", link.mtu.get())
        .unsigned("MinimumMTU", link.min_mtu.get())
        .unsigned("MaximumMTU", link.max_mtu.get())
        .hw_addr_non_null("HardwareAddress", &link.hw_addr.borrow())
        .hw_addr_non_null("PermanentHardwareAddress", &link.permanent_hw_addr.borrow())
        .hw_addr_non_null("BroadcastAddress", &link.bcast_addr.borrow())
        .in_addr_with_string_non_null(
            "IPv6LinkLocalAddress",
            AF_INET6,
            Some(link.ipv6ll_address.get().into()),
        )
        .pair_condition(is_wlan, "WirelessLanInterfaceType", wlan_iftype as u8)
        .pair_condition(
            is_wlan,
            "WirelessLanInterfaceTypeString",
            wlan_iftype.as_str(),
        )
        .string_non_empty("SSID", ssid.as_deref())
        .pair_condition(!ether_addr_is_null(&bssid), "BSSID", byte_array(&bssid))
        .string("AdministrativeState", link.state.get().as_str())
        .string("OperationalState", link.operstate.get().as_str())
        .string("CarrierState", link.carrier_state.get().map(|s| s.as_str()))
        .enumeration("AddressState", link.address_state.get().as_str())
        .enumeration("IPv4AddressState", link.ipv4_address_state.get().as_str())
        .enumeration("IPv6AddressState", link.ipv6_address_state.get().as_str())
        .enumeration("OnlineState", link.online_state.get().map(|s| s.as_str()));

    let network = link.network();
    let network = network.as_deref();
    let v = match network {
        Some(network) => network_append_json(network, v),
        None => v,
    };
    let v = match link.netdev() {
        Some(netdev) => v
            .string("NetDevFile", netdev.filename.as_str())
            .strv("NetDevFileDropins", &netdev.dropins),
        None => v,
    };
    let v = match &dev {
        Some(dev) => device_append_json(dev, v)?,
        None => v,
    };
    let v = match network {
        Some(network) => {
            let v = dns_append_json(m, link, network, v)?;
            let v = dnr_append_json(link, v)?;
            let v = ntp_append_json(link, network, v)?;
            let v = sip_append_json(link, network, v)?;
            let v = domains_append_json(m, link, network, false, v)?;
            let v = domains_append_json(m, link, network, true, v)?;
            let v = ntas_append_json(link, network, v);
            let v = dns_misc_append_json(link, network, v);
            let v = captive_portal_append_json(link, v)?;
            pref64_append_json(link, network, v)
        }
        None => v,
    };
    let v = addresses_append_json(link, false, v);
    let v = neighbors_append_json(link, v);
    let v = nexthops_append_json(m, Selection::Interface(link.ifindex), v);
    let v = routes_append_json(m, Selection::Interface(link.ifindex), v);
    let v = dhcp_server_append_json(m, link, v)?;
    let v = dhcp_client_append_json(link, network, v)?;
    let v = dhcp6_client_append_json(link, network, v)?;
    let v = match link.lldp_tx.borrow().as_ref() {
        Some(lldp_tx) => v.non_null("LLDP", lldp_tx.describe()?),
        None => v,
    };

    let (tx, rx) = link_get_bit_rates(m, link);
    let bit_rates = Builder::new()
        .unsigned("TxBitRate", tx)
        .unsigned("RxBitRate", rx);
    Ok(
        v.pair_condition(tx != u64::MAX && rx != u64::MAX, "BitRates", bit_rates)
            .build(),
    )
}

pub fn manager_build_json(m: &Manager) -> Result<Value> {
    let mut links = m.links();
    links.sort_by_key(|link| link.ifindex);
    let links = links
        .iter()
        .map(|link| link_build_json(m, link))
        .collect::<Result<Vec<_>>>()?;

    let v = Builder::new().non_empty("Interfaces", links);
    let v = nexthops_append_json(m, Selection::Interface(0), v);
    let v = routes_append_json(m, Selection::Interface(0), v);
    let rules = m
        .rules()
        .iter()
        .map(|rule| routing_policy_rule_build_json(m, rule))
        .collect::<Vec<_>>();
    Ok(v.non_empty("RoutingPolicyRules", rules).build())
}

#[cfg(test)]
#[path = "tests/json.rs"]
mod tests;
