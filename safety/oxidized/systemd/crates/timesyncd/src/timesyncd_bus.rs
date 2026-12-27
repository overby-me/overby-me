//! `src/timesync/timesyncd-bus.c`

use sd_basic::socket_address::sockaddr_in_addr;
use sd_basic::time::USEC_PER_SEC;
use sd_basic::{Result, log_error_errno};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_CONST as CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_util::bus_open_system_watch_bind_with_description;
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message, Vtable};
use sd_daemon_shared::bus_event::{bus_attach_event, bus_request_name_async};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_shared::dns_domain::dns_name_is_valid_or_address;

use crate::timesyncd_manager::{
    Manager, manager_connect, manager_flush_server_names, manager_set_server_name, timespec_to_usec,
};
use crate::timesyncd_server::{ServerType, server_name_new};

fn property_get_servers<const TYPE: u8>(m: &mut Manager, _: &(), reply: &mut Message) -> BusResult {
    let l: Vec<&str> = m.servers[usize::from(TYPE)]
        .iter()
        .map(|n| n.string.as_str())
        .collect();
    Ok(reply.append(&l)?)
}

fn method_set_runtime_servers(m: &mut Manager, _: &(), message: &Message) -> BusResult {
    let names = message.read_strv()?;
    if let Some(name) = names.iter().find(|n| !dns_name_is_valid_or_address(n)) {
        let message = format!("Invalid NTP server name or address, refusing: {name}");
        return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message));
    }
    if !bus_verify_polkit_async(
        m,
        message,
        "org.freedesktop.timesync1.set-runtime-servers",
        &[],
    )? {
        return Ok(());
    }

    manager_flush_server_names(m, ServerType::Runtime);
    for name in names {
        server_name_new(m, ServerType::Runtime, name);
    }

    // Do not wait before the first attempt.
    m.exhausted_servers = true;
    manager_set_server_name(m, None);
    let _ = manager_connect(m);
    Ok(message.reply_method_return(&())?)
}

fn property_get_current_server_name(m: &mut Manager, _: &(), reply: &mut Message) -> BusResult {
    Ok(reply.append(m.current_server().map_or("", |n| n.string.as_str()))?)
}

fn property_get_current_server_address(m: &mut Manager, _: &(), reply: &mut Message) -> BusResult {
    let address = m.current_address().and_then(sockaddr_in_addr);
    let (family, bytes) = match address {
        None => (libc::AF_UNSPEC, Vec::new()),
        Some(std::net::IpAddr::V4(a)) => (libc::AF_INET, a.octets().to_vec()),
        Some(std::net::IpAddr::V6(a)) => (libc::AF_INET6, a.octets().to_vec()),
    };
    Ok(reply.append(&(family, bytes))?)
}

#[expect(clippy::cast_precision_loss, reason = "the same arithmetic as in C")]
fn property_get_ntp_message(m: &mut Manager, _: &(), reply: &mut Message) -> BusResult {
    let msg = &m.ntpmsg;
    reply.with_container(
        sd_bus::bus_type::SD_BUS_TYPE_STRUCT,
        "uuuuittayttttbtt",
        |reply| -> Result {
            reply.append_args(&(
                u32::from(msg.leap()),
                u32::from(msg.version()),
                u32::from(msg.mode()),
                u32::from(msg.stratum),
                i32::from(msg.precision),
                msg.root_delay.to_usec(),
                msg.root_dispersion.to_usec(),
            ))?;
            reply.append(&msg.refid[..])?;
            reply.append_args(&(
                timespec_to_usec(&m.origin_time),
                msg.recv_time.to_usec(),
                msg.trans_time.to_usec(),
                timespec_to_usec(&m.dest_time),
                m.spike,
                m.packet_count,
                (m.samples_jitter * USEC_PER_SEC as f64) as u64,
            ))
        },
    )?;
    Ok(())
}

static MANAGER_VTABLE: Vtable<Manager, ()> = Vtable::new(
    0,
    &[
        Vtable::property(
            "LinkNTPServers",
            "as",
            property_get_servers::<{ ServerType::Link as u8 }>,
            EMITS_CHANGE,
        ),
        Vtable::property(
            "SystemNTPServers",
            "as",
            property_get_servers::<{ ServerType::System as u8 }>,
            EMITS_CHANGE,
        ),
        Vtable::property(
            "RuntimeNTPServers",
            "as",
            property_get_servers::<{ ServerType::Runtime as u8 }>,
            EMITS_CHANGE,
        ),
        Vtable::property(
            "FallbackNTPServers",
            "as",
            property_get_servers::<{ ServerType::Fallback as u8 }>,
            EMITS_CHANGE,
        ),
        Vtable::property("ServerName", "s", property_get_current_server_name, 0),
        Vtable::property(
            "ServerAddress",
            "(iay)",
            property_get_current_server_address,
            0,
        ),
        Vtable::property(
            "RootDistanceMaxUSec",
            "t",
            |m, _, r| Ok(r.append(&m.root_distance_max_usec)?),
            CONST,
        ),
        Vtable::property(
            "PollIntervalMinUSec",
            "t",
            |m, _, r| Ok(r.append(&m.poll_interval_min_usec)?),
            CONST,
        ),
        Vtable::property(
            "PollIntervalMaxUSec",
            "t",
            |m, _, r| Ok(r.append(&m.poll_interval_max_usec)?),
            CONST,
        ),
        Vtable::property(
            "PollIntervalUSec",
            "t",
            |m, _, r| Ok(r.append(&m.poll_interval_usec)?),
            0,
        ),
        Vtable::property(
            "NTPMessage",
            "(uuuuittayttttbtt)",
            property_get_ntp_message,
            EMITS_CHANGE,
        ),
        Vtable::property("Frequency", "x", |m, _, r| Ok(r.append(&m.drift_freq)?), 0),
        Vtable::method(
            "SetRuntimeNTPServers",
            &[("as", "runtime_servers")],
            &[],
            method_set_runtime_servers,
            UNPRIVILEGED,
        ),
    ],
);

pub static BUS_OBJECTS: [BusObjectImplementation<Manager, ()>; 2] = [
    BusObjectImplementation {
        vtables: &[&MANAGER_VTABLE],
        ..BusObjectImplementation::new(
            "/org/freedesktop/timesync1",
            "org.freedesktop.timesync1.Manager",
        )
    },
    log_control_object(),
];

pub fn manager_connect_bus(m: &mut Manager) -> Result {
    let bus = bus_open_system_watch_bind_with_description(Some("bus-api-timesync"))
        .map_err(|e| log_error_errno!(e, "Failed to connect to bus"))?;
    let objects = m.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &()))?;
    bus_attach_event(m, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(m, &bus, "org.freedesktop.timesync1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))
}
