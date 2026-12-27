//! `org.freedesktop.resolve1.DnssdService`

use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::bus_objects::SD_BUS_VTABLE_UNPRIVILEGED;
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::{BusResult, ObjectContext, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;

use crate::dnssd::{DnssdRegisteredService, dnssd_registered_service_unregister};
use crate::manager::BusObject;
use crate::prelude::*;

pub const DNSSD_PATH: &str = "/org/freedesktop/resolve1/dnssd";

/// Whoever registered the service may do it without being asked for a password.
pub fn bus_dnssd_method_unregister(
    m: &mut Manager,
    s: &Rc<DnssdRegisteredService>,
    message: &BusMessage,
) -> BusResult {
    let verified = bus_verify_polkit_async_full(
        m,
        message,
        "org.freedesktop.resolve1.unregister-service",
        &[],
        Some(s.originator),
        PolkitFlags::empty(),
    )?;
    if verified.is_none() {
        return Ok(()); // Polkit will call us back.
    }
    dnssd_registered_service_unregister(m, s);
    Ok(message.reply_method_return(&())?)
}

fn dnssd_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let Ok(Some(name)) = bus_path_decode(c.path, DNSSD_PATH) else {
        return Ok(None);
    };
    let service = m.dnssd_registered_services.get(&name);
    Ok(service.cloned().map(BusObject::Dnssd))
}

fn dnssd_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    m.dnssd_registered_services
        .values()
        .map(|s| Ok(bus_path_encode(DNSSD_PATH, &s.id)?))
        .collect()
}

static DNSSD_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::method(
            "Unregister",
            &[],
            &[],
            |m, o, message| bus_dnssd_method_unregister(m, o.dnssd()?, message),
            SD_BUS_VTABLE_UNPRIVILEGED,
        ),
        Vtable::signal("Conflicted", &[], 0),
    ],
);

pub const DNSSD_OBJECT: BusObjectImplementation<Manager, BusObject> = BusObjectImplementation {
    fallback_vtables: &[(&DNSSD_VTABLE, dnssd_object_find)],
    node_enumerator: Some(dnssd_node_enumerator),
    ..BusObjectImplementation::new(DNSSD_PATH, "org.freedesktop.resolve1.DnssdService")
};
