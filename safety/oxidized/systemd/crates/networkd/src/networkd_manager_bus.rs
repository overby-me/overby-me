//! The object `/org/freedesktop/network1`, with the methods of links that take an index.

use nix::sys::stat::stat;
use sd_basic::socket_netlink::netns_get_nsid;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::names::{BUS_ERROR_NETWORK_ALREADY_RELOADING, BUS_ERROR_NO_SUCH_LINK};
use sd_bus::{BusResult, Error, Message as BusMessage, ObjectPath, Vtable};
use sd_bus_shared::bus_message_util::bus_message_read_ifindex;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_varlink::json::{FormatFlags, format};

use crate::networkd_dhcp_server_bus::DHCP_SERVER_OBJECT;
use crate::networkd_dhcp4_bus::DHCP_CLIENT_OBJECT;
use crate::networkd_dhcp6_bus::DHCP6_CLIENT_OBJECT;
use crate::networkd_json::manager_build_json;
use crate::networkd_link::{link_get_by_index, link_get_by_name};
use crate::networkd_link_bus::*;
use crate::networkd_manager::{BusObject, manager_reload};
use crate::networkd_network_bus::NETWORK_OBJECT;
use crate::prelude::*;

const MANAGER_PATH: &str = "/org/freedesktop/network1";
const MANAGER_INTERFACE: &str = "org.freedesktop.network1.Manager";

fn method_list_links(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let links: Vec<(i32, String, ObjectPath<'_>)> = m
        .links_by_index
        .values()
        .map(|l| (l.ifindex, l.ifname().to_string(), link_bus_path(l).into()))
        .collect();
    Ok(message.reply_method_return(&(links,))?)
}

fn method_get_link_by_name(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let name: &str = message.read()?;
    let link = link_get_by_name(m, name)
        .ok()
        .ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_LINK, format!("Link {name} not known")))?;
    Ok(message.reply_method_return(&(link.ifindex, ObjectPath::from(link_bus_path(&link))))?)
}

/// Reads the index that calls about a link begin with.
fn read_link(m: &Manager, message: &BusMessage) -> BusResult<Rc<Link>> {
    let ifindex = bus_message_read_ifindex(message)?;
    link_get_by_index(m, ifindex)
        .ok()
        .ok_or_else(|| Error::new(BUS_ERROR_NO_SUCH_LINK, format!("Link {ifindex} not known")))
}

fn method_get_link_by_index(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let link = read_link(m, message)?;
    Ok(message.reply_method_return(&(&*link.ifname(), ObjectPath::from(link_bus_path(&link))))?)
}

fn call_link_method(
    m: &mut Manager,
    message: &BusMessage,
    handler: LinkMethodHandler,
) -> BusResult {
    let link = read_link(m, message)?;
    handler(m, &link, message)
}

fn bus_method_reload(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    if m.reloading.get() > 0 {
        return Err(Error::new(
            BUS_ERROR_NETWORK_ALREADY_RELOADING,
            "Already reloading.",
        ));
    }
    if !bus_verify_polkit_async(m, message, "org.freedesktop.network1.reload", &[])? {
        return Ok(());
    }
    manager_reload(m, Some(&bus_reload_reply(message)), true)?;
    if m.reloading.get() > 0 {
        return Ok(()); // The reply comes later.
    }
    Ok(message.reply_method_return(&())?)
}

fn bus_method_describe(m: &mut Manager, _: &BusObject, message: &BusMessage) -> BusResult {
    let v = manager_build_json(m).map_err(|e| log_error_errno!(e, "Failed to build JSON data"))?;
    let text = format(&v, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format JSON data"))?;
    Ok(message.reply_method_return(&(text,))?)
}

/// The inode number of our network namespace. It lets clients find out whether they are in the same one, which only privileged ones can
/// look up themselves. 0 if that fails.
pub fn network_namespace_inode() -> u64 {
    match stat("/proc/self/ns/net") {
        Ok(st) => st.st_ino,
        Err(e) => {
            log_warning_errno!(e, "Failed to stat network namespace, ignoring");
            0
        }
    }
}

fn property_get_namespace_id(_: &mut Manager, _: &BusObject, reply: &mut BusMessage) -> BusResult {
    Ok(reply.append(&network_namespace_inode())?)
}

/// Another ID of our network namespace, which it does not need to have.
fn property_get_namespace_nsid(
    _: &mut Manager,
    _: &BusObject,
    reply: &mut BusMessage,
) -> BusResult {
    let nsid = netns_get_nsid(None).unwrap_or_else(|e| {
        if e != Errno::ENODATA {
            log_warning_errno!(e, "Failed to query network nsid, ignoring");
        }
        u32::MAX
    });
    Ok(reply.append(&nsid)?)
}

macro_rules! state_property {
    ($field:ident) => {
        |m, _, reply| Ok(reply.append(m.$field.as_str())?)
    };
}

macro_rules! link_method {
    ($handler:expr) => {
        |m, _, message| call_link_method(m, message, $handler)
    };
}

static MANAGER_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::property(
            "OperationalState",
            "s",
            state_property!(operational_state),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "CarrierState",
            "s",
            |m, _, reply| Ok(reply.append(&m.carrier_state.map(|s| s.as_str()))?),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "AddressState",
            "s",
            state_property!(address_state),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "IPv4AddressState",
            "s",
            state_property!(ipv4_address_state),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "IPv6AddressState",
            "s",
            state_property!(ipv6_address_state),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "OnlineState",
            "s",
            |m, _, reply| Ok(reply.append(&m.online_state.map(|s| s.as_str()))?),
            EMITS_CHANGE,
        ),
        Vtable::property("NamespaceId", "t", property_get_namespace_id, CONST),
        Vtable::property("NamespaceNSID", "u", property_get_namespace_nsid, 0),
        Vtable::method(
            "ListLinks",
            &[],
            &[("a(iso)", "links")],
            method_list_links,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetLinkByName",
            &[("s", "name")],
            &[("i", "ifindex"), ("o", "path")],
            method_get_link_by_name,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetLinkByIndex",
            &[("i", "ifindex")],
            &[("s", "name"), ("o", "path")],
            method_get_link_by_index,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkNTP",
            &[("i", "ifindex"), ("as", "servers")],
            &[],
            link_method!(bus_link_method_set_ntp_servers),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNS",
            &[("i", "ifindex"), ("a(iay)", "addresses")],
            &[],
            link_method!(bus_link_method_set_dns_servers),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSEx",
            &[("i", "ifindex"), ("a(iayqs)", "addresses")],
            &[],
            link_method!(bus_link_method_set_dns_servers_ex),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDomains",
            &[("i", "ifindex"), ("a(sb)", "domains")],
            &[],
            link_method!(bus_link_method_set_domains),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDefaultRoute",
            &[("i", "ifindex"), ("b", "enable")],
            &[],
            link_method!(bus_link_method_set_default_route),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkLLMNR",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_llmnr),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkMulticastDNS",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_mdns),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSOverTLS",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_dns_over_tls),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSSEC",
            &[("i", "ifindex"), ("s", "mode")],
            &[],
            link_method!(bus_link_method_set_dnssec),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLinkDNSSECNegativeTrustAnchors",
            &[("i", "ifindex"), ("as", "names")],
            &[],
            link_method!(bus_link_method_set_dnssec_negative_trust_anchors),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RevertLinkNTP",
            &[("i", "ifindex")],
            &[],
            link_method!(bus_link_method_revert_ntp),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RevertLinkDNS",
            &[("i", "ifindex")],
            &[],
            link_method!(bus_link_method_revert_dns),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RenewLink",
            &[("i", "ifindex")],
            &[],
            link_method!(bus_link_method_renew),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ForceRenewLink",
            &[("i", "ifindex")],
            &[],
            link_method!(bus_link_method_force_renew),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ReconfigureLink",
            &[("i", "ifindex")],
            &[],
            link_method!(bus_link_method_reconfigure),
            UNPRIVILEGED,
        ),
        Vtable::method("Reload", &[], &[], bus_method_reload, UNPRIVILEGED),
        Vtable::method(
            "DescribeLink",
            &[("i", "ifindex")],
            &[("s", "json")],
            link_method!(bus_link_method_describe),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Describe",
            &[],
            &[("s", "json")],
            bus_method_describe,
            UNPRIVILEGED,
        ),
    ],
);

/// `manager_send_changed_strv()`
pub fn manager_send_changed(m: &mut Manager, properties: &[&str]) -> Result {
    bus_send_changed(m, MANAGER_PATH, MANAGER_INTERFACE, properties)
}

/// Tells everybody on the bus that these properties have new values, if we are connected.
pub fn bus_send_changed(
    m: &mut Manager,
    path: &str,
    interface: &str,
    properties: &[&str],
) -> Result {
    let Some(bus) = m.daemon.bus().filter(|bus| bus.is_ready()) else {
        return Ok(());
    };
    let objects = Rc::clone(&m.daemon.bus_event.objects);
    objects
        .emit_properties_changed(m, &bus, path, interface, Some(properties))
        .map_err(|e| e.errno())
}

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, BusObject> = BusObjectImplementation {
    vtables: &[&MANAGER_VTABLE],
    // The main implementation of the path of links has to come before the others.
    children: &[
        LINK_OBJECT,
        DHCP_SERVER_OBJECT,
        DHCP_CLIENT_OBJECT,
        DHCP6_CLIENT_OBJECT,
        NETWORK_OBJECT,
    ],
    ..BusObjectImplementation::new(MANAGER_PATH, MANAGER_INTERFACE)
};

#[cfg(test)]
#[path = "tests/networkd_manager_bus.rs"]
pub mod tests;
