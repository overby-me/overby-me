//! What a restarted networkd has to know: which addresses, nexthops and routes in the kernel are ours, and where they are from. The
//! service manager keeps it for us in a memfd.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::daemon_util::{notify_push_fd, notify_remove_fd_warn};
use sd_basic::in_addr_util::in_addr_prefix_to_string;
use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, MANDATORY, ParseFlags, REFUSE_NULL,
    RELAX, Value, VariantType,
};

use crate::networkd_address::{Address, address_get, log_address_debug};
use crate::networkd_json::{
    Selection, addresses_append_json, nexthops_append_json, routes_append_json,
};
use crate::networkd_link::link_get_by_index;
use crate::networkd_nexthop::{log_nexthop_debug, nexthop_get_by_id};
use crate::networkd_route::{Route, log_route_debug, route_get};
use crate::networkd_route_metric::RouteMetric;
use crate::networkd_route_nexthop::RouteNextHop;
use crate::prelude::*;

pub fn manager_serialize(m: &Manager) -> Result {
    log_debug!("Serializing...");

    let mut interfaces = Vec::new();
    for link in m.links() {
        use LinkState::*;
        if matches!(
            link.state.get(),
            Pending | Initialized | Configuring | Configured
        ) {
            let v = Builder::new().integer("Index", link.ifindex);
            interfaces.push(addresses_append_json(&link, true, v).build());
        }
    }
    let v = Builder::new().non_empty("Interfaces", interfaces);
    let v = nexthops_append_json(m, Selection::Serializing, v);
    let v = routes_append_json(m, Selection::Serializing, v).build();
    if v.as_object().is_none_or(|v| v.is_empty()) {
        log_debug!("There is nothing to serialize.");
        let _ = notify_remove_fd_warn("manager-serialization");
        return Ok(());
    }

    let dump = json::format(&v, FormatFlags::empty())?;
    let fd = memfd_new_and_seal_string(Some("serialization"), &dump)?;
    notify_push_fd(fd.as_fd(), "manager-serialization")
        .map_err(|e| log_debug_errno!(e, "Failed to push serialization file descriptor"))?;
    log_debug!("Serialization completed.");
    Ok(())
}

/// Hands the descriptor back if it is something else.
pub fn manager_set_serialization_fd(
    m: &mut Manager,
    fd: OwnedFd,
    name: &str,
) -> std::result::Result<(), OwnedFd> {
    if !name.starts_with("manager-serialization") || m.serialization_fd.is_some() {
        return Err(fd);
    }
    m.serialization_fd = Some(fd);
    Ok(())
}

fn dispatch_config_source(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    source: &mut Option<NetworkConfigSource>,
) -> Result {
    json::dispatch_enum(name, v, flags, source, NetworkConfigSource::from_string)
}

fn dispatch<T: Default>(v: &Value, table: &[DispatchField<T>]) -> Result<T> {
    let mut p = T::default();
    json::dispatch(v, table, DispatchFlags::ALLOW_EXTENSIONS, &mut p)?;
    Ok(p)
}

/// An address that has to be of `family`. There may be none if it is `optional`. An error is what to log.
fn parse_address(
    family: i32,
    bytes: &[u8],
    what: &str,
    optional: bool,
) -> std::result::Result<Option<IpAddr>, String> {
    if optional && bytes.is_empty() {
        return Ok(None);
    }
    let address = match family {
        AF_INET => <[u8; 4]>::try_from(bytes).ok().map(IpAddr::from),
        _ => <[u8; 16]>::try_from(bytes).ok().map(IpAddr::from),
    };
    if address.is_some() {
        return Ok(address);
    }
    let family = af_to_ipv4_ipv6(family).unwrap_or("n/a");
    Err(format!(
        "Dispatched {what} size ({}) is incompatible with the family ({family}).",
        bytes.len()
    ))
}

fn invalid(message: &str) -> Errno {
    log_debug!("{message}");
    Errno::EINVAL
}

#[derive(Default)]
struct AddressParam {
    family: i32,
    address: Vec<u8>,
    peer: Vec<u8>,
    prefixlen: u8,
    source: Option<NetworkConfigSource>,
    provider: Vec<u8>,
}

fn link_deserialize_address(link: &Link, v: &Value) -> Result {
    static TABLE: &[DispatchField<AddressParam>] = dispatch_table! { AddressParam;
        "Family",         _,                   json::dispatch_address_family, family,    MANDATORY;
        "Address",        VariantType::Array,  json::dispatch_byte_array,     address,   MANDATORY;
        "Peer",           VariantType::Array,  json::dispatch_byte_array,     peer,      0;
        "PrefixLength",   _,                   json::dispatch_uint8,          prefixlen, MANDATORY;
        "ConfigSource",   VariantType::String, dispatch_config_source,        source,    MANDATORY;
        "ConfigProvider", VariantType::Array,  json::dispatch_byte_array,     provider,  0;
    };

    let p = dispatch(v, TABLE).map_err(|e| {
        log_link_debug_errno!(link, e, "Failed to dispatch address from json variant")
    })?;
    let parse = |bytes: &[u8], what, optional| {
        parse_address(p.family, bytes, what, optional).map_err(|message| {
            log_link_debug!(link, "{message}");
            Errno::EINVAL
        })
    };
    let address = parse(&p.address, "address", false)?.ok_or(Errno::EINVAL)?;
    let peer = parse(&p.peer, "peer address", true)?;
    let provider = parse(&p.provider, "provider address", true)?;

    let tmp = Address {
        family: p.family,
        prefixlen: Cell::new(p.prefixlen),
        in_addr: address,
        in_addr_peer: Cell::new(peer),
        ..Default::default()
    };
    let Some(address) = address_get(link, &tmp) else {
        let prefix = in_addr_prefix_to_string(address, p.prefixlen.into());
        log_link_debug_errno!(
            link,
            Errno::ENOENT,
            "Cannot find deserialized address {prefix}"
        );
        return Ok(());
    };
    if address.source.get() != NetworkConfigSource::Foreign {
        return Ok(());
    }

    address.source.set(p.source.ok_or(Errno::EINVAL)?);
    if provider.is_some() {
        address.provider.set(provider);
    }
    log_address_debug(&address, "Deserialized", link);
    Ok(())
}

/// Goes on after an error, and returns the first one.
fn for_each(v: Option<&Value>, mut f: impl FnMut(&Value) -> Result) -> Result {
    let elements = v.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let mut ret = Ok(());
    for element in elements {
        ret = ret.and(f(element));
    }
    ret
}

#[derive(Default)]
struct LinkParam {
    ifindex: i32,
    addresses: Value,
}

fn manager_deserialize_link(m: &Manager, v: &Value) -> Result {
    static TABLE: &[DispatchField<LinkParam>] = dispatch_table! { LinkParam;
        "Index",     _,                  json::dispatch_ifindex, ifindex,   MANDATORY | REFUSE_NULL;
        "Addresses", VariantType::Array, json::dispatch_variant, addresses, 0;
    };

    let p = dispatch(v, TABLE)
        .map_err(|e| log_debug_errno!(e, "Failed to dispatch interface from json variant"))?;
    match link_get_by_index(m, p.ifindex) {
        Ok(link) => for_each(Some(&p.addresses), |i| link_deserialize_address(&link, i)),
        Err(e) => {
            log_debug_errno!(
                e,
                "No interface with deserialized ifindex ({}) found",
                p.ifindex
            );
            Ok(())
        }
    }
}

#[derive(Default)]
struct NextHopParam {
    id: u32,
    family: i32,
    source: Option<NetworkConfigSource>,
    provider: Vec<u8>,
}

fn manager_deserialize_nexthop(m: &Manager, v: &Value) -> Result {
    static TABLE: &[DispatchField<NextHopParam>] = dispatch_table! { NextHopParam;
        "ID",             _,                   json::dispatch_uint32,         id,       MANDATORY;
        "Family",         _,                   json::dispatch_address_family, family,   MANDATORY;
        "ConfigSource",   VariantType::String, dispatch_config_source,        source,   MANDATORY;
        "ConfigProvider", VariantType::Array,  json::dispatch_byte_array,     provider, 0;
    };

    let p = dispatch(v, TABLE)
        .map_err(|e| log_debug_errno!(e, "Failed to dispatch nexthop from json variant"))?;
    if p.id == 0 {
        return Err(invalid("Dispatched nexthop ID is zero."));
    }
    let provider = parse_address(p.family, &p.provider, "provider address", true)
        .map_err(|message| invalid(&message))?;

    let Some(nexthop) = nexthop_get_by_id(m, p.id) else {
        log_debug_errno!(
            Errno::ENOENT,
            "Cannot find deserialized nexthop (ID={})",
            p.id
        );
        return Ok(());
    };
    if nexthop.source.get() != NetworkConfigSource::Foreign {
        return Ok(());
    }

    nexthop.source.set(p.source.ok_or(Errno::EINVAL)?);
    if provider.is_some() {
        nexthop.provider.set(provider);
    }
    log_nexthop_debug(&nexthop, "Deserialized", m);
    Ok(())
}

#[derive(Default)]
struct RouteParam {
    family: i32,
    dst_prefixlen: u8,
    src_prefixlen: u8,
    tos: u8,
    protocol: u8,
    scope: u8,
    route_type: u8,
    flags: u32,
    dst: Vec<u8>,
    src: Vec<u8>,
    priority: u32,
    prefsrc: Vec<u8>,
    table: u32,
    gw: Vec<u8>,
    ifindex: i32,
    nexthop_id: u32,
    metrics: Vec<u8>,
    tcp_congestion_control_algo: Option<String>,
    source: Option<NetworkConfigSource>,
    provider: Vec<u8>,
}

fn manager_deserialize_route(m: &Manager, v: &Value) -> Result {
    static TABLE: &[DispatchField<RouteParam>] = dispatch_table! { RouteParam;
        "Family",                        _,                   json::dispatch_address_family, family,        MANDATORY;
        "DestinationPrefixLength",       _,                   json::dispatch_uint8,          dst_prefixlen, MANDATORY;
        "SourcePrefixLength",            _,                   json::dispatch_uint8,          src_prefixlen, 0;
        "TOS",                           _,                   json::dispatch_uint8,          tos,           MANDATORY;
        "Protocol",                      _,                   json::dispatch_uint8,          protocol,      MANDATORY;
        "Scope",                         _,                   json::dispatch_uint8,          scope,         MANDATORY;
        "Type",                          _,                   json::dispatch_uint8,          route_type,    MANDATORY;
        "Flags",                         _,                   json::dispatch_uint32,         flags,         MANDATORY;
        "Destination",                   VariantType::Array,  json::dispatch_byte_array,     dst,           MANDATORY;
        "Source",                        VariantType::Array,  json::dispatch_byte_array,     src,           0;
        "Priority",                      _,                   json::dispatch_uint32,         priority,      MANDATORY;
        "PreferredSource",               VariantType::Array,  json::dispatch_byte_array,     prefsrc,       0;
        "Table",                         _,                   json::dispatch_uint32,         table,         MANDATORY;
        "Gateway",                       VariantType::Array,  json::dispatch_byte_array,     gw,            0;
        "InterfaceIndex",                _,                   json::dispatch_ifindex,        ifindex,       MANDATORY | RELAX;
        "NextHopID",                     _,                   json::dispatch_uint32,         nexthop_id,    0;
        "Metrics",                       VariantType::Array,  json::dispatch_byte_array,     metrics,       0;
        "TCPCongestionControlAlgorithm", VariantType::String, json::dispatch_string,         tcp_congestion_control_algo, 0;
        "ConfigSource",                  VariantType::String, dispatch_config_source,        source,        MANDATORY;
        "ConfigProvider",                VariantType::Array,  json::dispatch_byte_array,     provider,      0;
    };

    let p = dispatch(v, TABLE)
        .map_err(|e| log_debug_errno!(e, "Failed to dispatch route from json variant"))?;
    let parse = |bytes: &[u8], what, optional| {
        parse_address(p.family, bytes, what, optional).map_err(|message| invalid(&message))
    };
    let null = if p.family == AF_INET {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let dst = parse(&p.dst, "destination address", false)?.unwrap_or(null);
    let src = parse(&p.src, "source address", true)?.unwrap_or(null);
    let prefsrc = parse(&p.prefsrc, "preferred source address", true)?.unwrap_or(null);
    let (gw_family, gw) = if p.gw.is_empty() {
        (AF_UNSPEC, None)
    } else if let Ok(gw) = <[u8; 4]>::try_from(p.gw.as_slice()) {
        (AF_INET, Some(gw.into()))
    } else if let Ok(gw) = <[u8; 16]>::try_from(p.gw.as_slice()) {
        (AF_INET6, Some(gw.into()))
    } else {
        return Err(invalid(&format!(
            "Dispatched gateway address size ({}) is invalid.",
            p.gw.len()
        )));
    };
    let (metrics, rest) = p.metrics.as_chunks();
    if !rest.is_empty() {
        return Err(invalid(&format!(
            "Dispatched route metric size ({}) is invalid.",
            p.metrics.len()
        )));
    }
    let provider = parse(&p.provider, "provider address", true)?;

    let source = p.source.ok_or(Errno::EINVAL)?;
    let tmp = Route {
        family: p.family,
        dst_prefixlen: p.dst_prefixlen,
        src_prefixlen: p.src_prefixlen,
        tos: p.tos,
        protocol: p.protocol,
        scope: p.scope,
        source: Cell::new(source),
        route_type: p.route_type,
        flags: p.flags,
        dst,
        src,
        prefsrc,
        priority: p.priority,
        table: p.table,
        nexthop: RouteNextHop {
            family: gw_family,
            gw,
            ifindex: p.ifindex,
            ..Default::default()
        },
        nexthop_id: p.nexthop_id,
        metric: RefCell::new(RouteMetric {
            metrics: metrics.iter().map(|m| u32::from_ne_bytes(*m)).collect(),
            tcp_congestion_control_algo: p.tcp_congestion_control_algo,
            ..Default::default()
        }),
        ..Default::default()
    };
    let Some(route) = route_get(m, &tmp) else {
        log_route_debug(&tmp, "Cannot find deserialized", m);
        return Ok(());
    };
    if route.source.get() != NetworkConfigSource::Foreign {
        return Ok(());
    }

    route.source.set(source);
    if provider.is_some() {
        route.provider.set(provider);
    }
    log_route_debug(&route, "Deserialized", m);
    Ok(())
}

/// What is not there any more is skipped, as is what somebody else takes for its own.
pub fn manager_deserialize(m: &mut Manager) -> Result {
    let Some(fd) = m.serialization_fd.take() else {
        return Ok(());
    };
    log_debug!("Deserializing...");

    let v = json::parse_file(&mut File::from(fd), None, ParseFlags::empty()).map_err(|e| {
        log_debug_errno!(
            e.errno,
            "Failed to parse json (line={}, column={})",
            e.line,
            e.column
        )
    })?;
    let r = for_each(v.get("Interfaces"), |i| manager_deserialize_link(m, i));
    let r = r.and(for_each(v.get("NextHops"), |i| {
        manager_deserialize_nexthop(m, i)
    }));
    let r = r.and(for_each(v.get("Routes"), |i| {
        manager_deserialize_route(m, i)
    }));
    log_debug!("Deserialization completed.");
    r
}
