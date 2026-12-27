//! The objects of .network files below `/org/freedesktop/network1/network`.

use sd_basic::ether_addr_util::hw_addr_to_string;
use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::bus_objects::SD_BUS_VTABLE_PROPERTY_CONST as CONST;
use sd_bus::{BusResult, Message as BusMessage, ObjectContext, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;

use crate::networkd_manager::BusObject;
use crate::networkd_network::network_get_by_name;
use crate::prelude::*;

const NETWORK_PATH: &str = "/org/freedesktop/network1/network";

fn property_get_hw_addrs(_: &mut Manager, o: &BusObject, reply: &mut BusMessage) -> BusResult {
    let addresses: Vec<String> = o
        .network()?
        .match_
        .hw_addr
        .iter()
        .map(hw_addr_to_string)
        .collect();
    Ok(reply.append(&addresses)?)
}

macro_rules! network_property {
    ($($field:ident).+) => {
        |_, o, reply| Ok(reply.append(&o.network()?.$($field).+)?)
    };
}

static NETWORK_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::property("Description", "s", network_property!(description), CONST),
        Vtable::property("SourcePath", "s", network_property!(filename), CONST),
        Vtable::property("MatchMAC", "as", property_get_hw_addrs, CONST),
        Vtable::property("MatchPath", "as", network_property!(match_.path), CONST),
        Vtable::property("MatchDriver", "as", network_property!(match_.driver), CONST),
        Vtable::property("MatchType", "as", network_property!(match_.iftype), CONST),
        Vtable::property("MatchName", "as", network_property!(match_.ifname), CONST),
    ],
);

fn network_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.networks
        .values()
        .map(|network| bus_path_encode(NETWORK_PATH, &network.name))
        .collect::<Result<_>>()?)
}

fn network_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let Ok(Some(name)) = bus_path_decode(c.path, NETWORK_PATH) else {
        return Ok(None);
    };
    Ok(network_get_by_name(m, &name).ok().map(BusObject::Network))
}

pub const NETWORK_OBJECT: BusObjectImplementation<Manager, BusObject> = BusObjectImplementation {
    fallback_vtables: &[(&NETWORK_VTABLE, network_object_find)],
    node_enumerator: Some(network_node_enumerator),
    ..BusObjectImplementation::new(NETWORK_PATH, "org.freedesktop.network1.Network")
};
