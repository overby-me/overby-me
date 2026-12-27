//! What the bus says about the DHCPv4 client of a link.

use sd_bus::bus_objects::SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE;
use sd_bus::{BusResult, Message as BusMessage, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;

use crate::networkd_link_bus::{LINK_PATH, link_bus_path, link_node_enumerator, link_object_find};
use crate::networkd_manager::BusObject;
use crate::networkd_manager_bus::bus_send_changed;
use crate::prelude::*;

const DHCP_CLIENT_INTERFACE: &str = "org.freedesktop.network1.DHCPv4Client";

fn property_get_dhcp_client_state(
    _: &mut Manager,
    o: &BusObject,
    reply: &mut BusMessage,
) -> BusResult {
    let state = o
        .link()?
        .dhcp_client
        .borrow()
        .as_ref()
        .map_or("disabled", |c| c.get_state().as_str());
    Ok(reply.append(state)?)
}

/// To be called by the callback of the client.
pub fn dhcp_client_callback_bus(m: &mut Manager, link: &Rc<Link>) -> Result {
    bus_send_changed(m, &link_bus_path(link), DHCP_CLIENT_INTERFACE, &["State"])
}

static DHCP_CLIENT_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[Vtable::property(
        "State",
        "s",
        property_get_dhcp_client_state,
        EMITS_CHANGE,
    )],
);

pub const DHCP_CLIENT_OBJECT: BusObjectImplementation<Manager, BusObject> =
    BusObjectImplementation {
        fallback_vtables: &[(&DHCP_CLIENT_VTABLE, link_object_find)],
        node_enumerator: Some(link_node_enumerator),
        ..BusObjectImplementation::new(LINK_PATH, DHCP_CLIENT_INTERFACE)
    };
