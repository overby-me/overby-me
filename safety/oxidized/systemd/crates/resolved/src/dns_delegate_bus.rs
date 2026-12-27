//! `org.freedesktop.resolve1.DnsDelegate`

use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::{BusResult, ObjectContext, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;

use crate::bus::{bus_dns_server_append, bus_dns_servers_append};
use crate::link_bus::append_search_domains;
use crate::manager::BusObject;
use crate::prelude::*;

const DNS_DELEGATE_PATH: &str = "/org/freedesktop/resolve1/dns_delegate";

fn dns_delegate_object_find(
    m: &mut Manager,
    c: &ObjectContext<'_>,
) -> BusResult<Option<BusObject>> {
    let Ok(Some(id)) = bus_path_decode(c.path, DNS_DELEGATE_PATH) else {
        return Ok(None);
    };
    Ok(m.delegates.get(&id).cloned().map(BusObject::Delegate))
}

pub fn dns_delegate_bus_path(d: &DnsDelegate) -> String {
    // It only fails if the prefix is no path.
    bus_path_encode(DNS_DELEGATE_PATH, &d.id).unwrap_or_default()
}

fn dns_delegate_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.delegates
        .values()
        .map(|d| dns_delegate_bus_path(d))
        .collect())
}

static DNS_DELEGATE_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::property(
            "DNS",
            "a(iiayqs)",
            |_, o, reply| {
                let servers = o.delegate()?.dns_servers.to_vec();
                Ok(bus_dns_servers_append(reply, &servers, true, true)?)
            },
            0,
        ),
        Vtable::property(
            "CurrentDNSServer",
            "(iiayqs)",
            |_, o, reply| {
                let s = o.delegate()?.current_dns_server.get();
                Ok(bus_dns_server_append(reply, s.as_deref(), true, true)?)
            },
            0,
        ),
        Vtable::property(
            "Domains",
            "a(sb)",
            |_, o, reply| Ok(append_search_domains(reply, &o.delegate()?.search_domains)?),
            0,
        ),
        Vtable::property(
            "DefaultRoute",
            "b",
            |_, o, reply| Ok(reply.append(&o.delegate()?.default_route.get().unwrap_or(false))?),
            0,
        ),
    ],
);

pub const DNS_DELEGATE_OBJECT: BusObjectImplementation<Manager, BusObject> =
    BusObjectImplementation {
        fallback_vtables: &[(&DNS_DELEGATE_VTABLE, dns_delegate_object_find)],
        node_enumerator: Some(dns_delegate_node_enumerator),
        ..BusObjectImplementation::new(DNS_DELEGATE_PATH, "org.freedesktop.resolve1.DnsDelegate")
    };
