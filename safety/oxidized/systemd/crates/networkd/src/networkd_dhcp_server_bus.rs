//! What the bus says about the DHCPv4 server of a link.

use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
};
use sd_bus::names::SD_BUS_ERROR_NOT_SUPPORTED;
use sd_bus::{BusResult, Error, Message as BusMessage, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;

use crate::networkd_link_bus::{LINK_PATH, link_bus_path, link_node_enumerator, link_object_find};
use crate::networkd_manager::BusObject;
use crate::networkd_manager_bus::bus_send_changed;
use crate::prelude::*;

const DHCP_SERVER_INTERFACE: &str = "org.freedesktop.network1.DHCPServer";

fn property_get_leases(_: &mut Manager, o: &BusObject, reply: &mut BusMessage) -> BusResult {
    let link = o.link()?;
    let Some(s) = link.dhcp_server.borrow().clone() else {
        let text = format!("Link {} has no DHCP server.", link.ifname());
        return Err(Error::new(SD_BUS_ERROR_NOT_SUPPORTED, text));
    };
    let leases = s.get_bound_leases();
    let leases: Vec<_> = leases
        .iter()
        .map(|lease| {
            let client_id = lease.client_id.get_raw().unwrap_or_default();
            let (address, gateway) = (lease.address.octets(), lease.gateway.octets());
            (
                AF_INET as u32,
                client_id.to_vec(),
                address,
                gateway,
                lease.hw_addr.bytes(),
                lease.expiration,
            )
        })
        .collect();
    Ok(reply.append(&leases)?)
}

fn property_get_pool_size(_: &mut Manager, o: &BusObject, reply: &mut BusMessage) -> BusResult {
    Ok(reply.append(
        &o.link()?
            .dhcp_server
            .borrow()
            .as_ref()
            .map_or(u32::MAX, |s| s.pool_size()),
    )?)
}

fn property_get_pool_offset(_: &mut Manager, o: &BusObject, reply: &mut BusMessage) -> BusResult {
    Ok(reply.append(
        &o.link()?
            .dhcp_server
            .borrow()
            .as_ref()
            .map_or(u32::MAX, |s| s.pool_offset()),
    )?)
}

/// For events of the server that changed its leases.
pub fn dhcp_server_callback(m: &mut Manager, link: &Rc<Link>) {
    // Nobody waits for this.
    let _ = bus_send_changed(m, &link_bus_path(link), DHCP_SERVER_INTERFACE, &["Leases"]);
}

static DHCP_SERVER_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::property("Leases", "a(uayayayayt)", property_get_leases, EMITS_CHANGE),
        Vtable::property("PoolSize", "u", property_get_pool_size, CONST),
        Vtable::property("PoolOffset", "u", property_get_pool_offset, CONST),
    ],
);

pub const DHCP_SERVER_OBJECT: BusObjectImplementation<Manager, BusObject> =
    BusObjectImplementation {
        fallback_vtables: &[(&DHCP_SERVER_VTABLE, link_object_find)],
        node_enumerator: Some(link_node_enumerator),
        ..BusObjectImplementation::new(LINK_PATH, DHCP_SERVER_INTERFACE)
    };
