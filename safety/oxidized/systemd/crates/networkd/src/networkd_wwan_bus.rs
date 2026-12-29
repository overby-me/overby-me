//! What is said between us and ModemManager.
//!
//! Once we are connected to the bus we ask for the modems that there are, if ModemManager runs. Signals tell when it starts or stops, and
//! about modems that come and go, their states, and their bearers. The bearers of a modem go with it.
//!
//! To connect takes a call to the modem, with the settings of the .network file of its interface. The name of the interface is only known
//! once we have read the ports of the modem. When a modem is found, or not connected anymore, we make this call. It can fail, for which
//! reason a timer does it again and again.

use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::in_addr_util::in_addr_from_string;
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;
use sd_basic::{log_error_errno_field, log_full_errno_field, log_warning_errno_field};
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_DICT_ENTRY};
use sd_bus::names::SD_BUS_ERROR_UNKNOWN_METHOD;
use sd_bus::{Bus, DictEntry, Encode, Message as BusMessage, ObjectPath, Variant};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_message_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_util::{
    bus_log_create_error, bus_log_parse_error, bus_log_parse_error_debug,
};
use sd_daemon_shared::BusSlot;
use sd_daemon_shared::bus_event::{
    bus_add_match_async, bus_add_match_async_floating, bus_call_async, bus_call_async_floating,
    bus_call_method_async, bus_match_signal_async_floating,
};
use sd_event::{Enabled, SourceId};

use crate::forward::*;
use crate::networkd_link::link_get_by_name;
use crate::networkd_wwan::*;
use crate::prelude::*;

const RECONNECT_TIMEOUT_USEC: Usec = 30 * USEC_PER_SEC;

const MODEM_MANAGER: &str = "org.freedesktop.ModemManager1";
const MODEM_MANAGER_PATH: &str = "/org/freedesktop/ModemManager1";
const MODEM_INTERFACE: &str = "org.freedesktop.ModemManager1.Modem";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// `MM_MODEM_STATE_*`
const MM_MODEM_STATE_LOCKED: i32 = 2;
const MM_MODEM_STATE_CONNECTING: i32 = 10;
const MM_MODEM_STATE_CONNECTED: i32 = 11;

const MM_MODEM_STATE_FAILED_REASON_UNKNOWN: u32 = 1;

const MM_MODEM_PORT_TYPE_NET: u32 = 2;

fn modem_state_failed_reason_str(reason: u32) -> &'static str {
    match reason {
        MM_MODEM_STATE_FAILED_REASON_NONE => "No error",
        MM_MODEM_STATE_FAILED_REASON_UNKNOWN => "Unknown error",
        2 => "SIM is required, but missing",
        3 => "SIM is available, but unusable",
        4 => "Unknown modem capabilities",
        5 => "eSIM is not initialized",
        _ => "unknown reason",
    }
}

fn strnull(s: &RefCell<Option<String>>) -> String {
    s.borrow().clone().unwrap_or_else(|| "(null)".into())
}

/// What log messages call the modem.
fn modem_name(modem: &Modem) -> String {
    format!("{} {}", strnull(&modem.manufacturer), strnull(&modem.model))
}

fn bus(m: &Manager) -> Result<Bus> {
    m.daemon.bus().ok_or(Errno::ENOTCONN)
}

// Bearers

fn map_name(b: &mut Rc<Bearer>, _: &str, message: &BusMessage) -> Result {
    let s: &str = message.read()?;
    // The interface loses its name when the connection ends. We keep it, for the link to be found.
    if b.name.borrow().as_ref().is_none_or(String::is_empty) {
        bearer_set_name(b, s);
    }
    Ok(())
}

fn map_dns(b: &mut Rc<Bearer>, _: &str, message: &BusMessage) -> Result {
    let a = in_addr_port_ifindex_name_from_string_auto(message.read()?)?;
    b.dns.borrow_mut().push(a);
    Ok(())
}

fn read_in4(message: &BusMessage) -> Result<Ipv4Addr> {
    match in_addr_from_string(AF_INET, message.read()?)? {
        IpAddr::V4(a) => Ok(a),
        IpAddr::V6(_) => Err(Errno::EINVAL),
    }
}

fn read_in6(message: &BusMessage) -> Result<Ipv6Addr> {
    match in_addr_from_string(AF_INET6, message.read()?)? {
        IpAddr::V6(a) => Ok(a),
        IpAddr::V4(_) => Err(Errno::EINVAL),
    }
}

fn read_prefixlen(message: &BusMessage, family: i32) -> Result<u8> {
    let p: u32 = message.read()?;
    let max = if family == AF_INET { 32 } else { 128 };
    u8::try_from(p).ok().filter(|p| *p <= max).ok_or_else(|| {
        log_debug!(
            "Bearer has invalid prefix length {p} for {} address, ignoring.",
            af_to_ipv4_ipv6(family).unwrap_or("n/a")
        );
        Errno::EINVAL
    })
}

macro_rules! map_cell {
    ($($field:ident).+, $read:expr) => {
        |object, _, message| {
            object.$($field).+.set($read(message)?);
            Ok(())
        }
    };
}

static IP4_CONFIG_MAP: &[BusPropertiesMap<Rc<Bearer>>] = &[
    bus_property!("method", "u", => map_cell!(ip4.method, BusMessage::read)),
    bus_property!("address", "s", => map_cell!(ip4.address, read_in4)),
    bus_property!("prefix", "u", => map_cell!(ip4.prefixlen, |message| read_prefixlen(message, AF_INET))),
    bus_property!("dns1", "s", => map_dns),
    bus_property!("dns2", "s", => map_dns),
    bus_property!("dns3", "s", => map_dns),
    bus_property!("gateway", "s", => map_cell!(ip4.gateway, read_in4)),
];

static IP6_CONFIG_MAP: &[BusPropertiesMap<Rc<Bearer>>] = &[
    bus_property!("method", "u", => map_cell!(ip6.method, BusMessage::read)),
    bus_property!("address", "s", => map_cell!(ip6.address, read_in6)),
    bus_property!("prefix", "u", => map_cell!(ip6.prefixlen, |message| read_prefixlen(message, AF_INET6))),
    bus_property!("dns1", "s", => map_dns),
    bus_property!("dns2", "s", => map_dns),
    bus_property!("dns3", "s", => map_dns),
    bus_property!("gateway", "s", => map_cell!(ip6.gateway, read_in6)),
];

fn map_ip4_config(b: &mut Rc<Bearer>, _: &str, message: &BusMessage) -> Result {
    b.ip_type.set(b.ip_type.get() | AddressFamily::IPV4);
    bus_message_map_all_properties(message, IP4_CONFIG_MAP, b)
}

fn map_ip6_config(b: &mut Rc<Bearer>, _: &str, message: &BusMessage) -> Result {
    b.ip_type.set(b.ip_type.get() | AddressFamily::IPV6);
    bus_message_map_all_properties(message, IP6_CONFIG_MAP, b)
}

static BEARER_MAP: &[BusPropertiesMap<Rc<Bearer>>] = &[
    bus_property!("Interface", "s", => map_name),
    bus_property!("Connected", "b", => map_cell!(connected, BusMessage::read)),
    bus_property!("Ip4Config", "a{sv}", => map_ip4_config),
    bus_property!("Ip6Config", "a{sv}", => map_ip6_config),
    // Nothing of it is used, but a change of the options is a reason to look at the link.
    bus_property!("Properties", "a{sv}", => |_, _, message| message.skip(Some("a{sv}")).map(drop)),
];

/// Whether there is any of the properties in the map.
fn bus_message_contains_properties<T>(
    message: &BusMessage,
    map: &[BusPropertiesMap<T>],
) -> Result<bool> {
    let r: Result<bool> = (|| {
        let mut found = false;
        message.enter_container(SD_BUS_TYPE_ARRAY, Some("{sv}"))?;
        while message.enter_container(SD_BUS_TYPE_DICT_ENTRY, Some("sv"))? {
            let member: &str = message.read()?;
            found |= map.iter().any(|p| p.member == member);
            message.skip(Some("v"))?;
            message.exit_container()?;
        }
        message.exit_container()?;
        Ok(found)
    })();
    r.map_err(bus_log_parse_error_debug)
}

/// Gets the reply to GetAll(), or the signal PropertiesChanged. Both are expected to begin with the name of the interface.
fn bearer_get_all_handler(m: &mut Manager, message: &BusMessage, b: &Rc<Bearer>) -> Result {
    b.slot_getall.take();

    if let Some(e) = message.error() {
        // The bearer may be gone already.
        let level = if e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno_field!(
            level,
            e,
            "Could not get properties of bearer \"{}\": {}",
            b.path,
            e.bus_error_message()
        );
        bearer_drop(m, b);
        return Ok(());
    }

    let parsing = |e| {
        log_warning_errno!(
            e,
            "Failed while parsing properties of bearer \"{}\"",
            b.path
        )
    };
    message.skip(Some("s")).map_err(parsing)?;
    let found = bus_message_contains_properties(message, BEARER_MAP).map_err(|e| {
        log_warning_errno!(e, "Failed to check properties of bearer \"{}\"", b.path)
    })?;
    // Counters of traffic for example change all the time, which does not concern the link.
    if !found {
        return Ok(());
    }

    message.rewind(true).map_err(|e| {
        log_full_errno_field!(
            LOG_WARNING,
            e,
            "Failed to rewind properties of bearer \"{}\"",
            b.path
        )
    })?;
    message.skip(Some("s")).map_err(parsing)?;
    bus_message_map_all_properties(message, BEARER_MAP, &mut Rc::clone(b)).map_err(|e| {
        log_warning_errno!(e, "Failed to parse properties of bearer \"{}\"", b.path)
    })?;

    if let Some(modem) = b.modem.upgrade() {
        if let Some(name) = &*b.name.borrow() {
            let not = if b.connected.get() { "" } else { " not" };
            log_info!(
                "{name}: ModemManager announces {} is{not} connected.",
                modem_name(&modem)
            );
        }
        if b.connected.get() {
            modem.reconnect_state.set(ModemReconnectState::Done);
        }
    }
    bearer_update_link(m, b)
}

fn bearer_initialize(m: &mut Manager, b: &Rc<Bearer>) -> Result {
    b.slot_getall.take();

    let weak = Rc::downgrade(b);
    let slot = bus(m)
        .and_then(|bus| {
            bus_call_method_async(
                m,
                &bus,
                MODEM_MANAGER,
                &b.path,
                PROPERTIES,
                "GetAll",
                &("org.freedesktop.ModemManager1.Bearer",),
                Rc::new(move |m, message| {
                    if let Some(b) = weak.upgrade() {
                        // Failures were logged.
                        let _ = bearer_get_all_handler(m, message, &b);
                    }
                }),
            )
        })
        .map_err(|e| log_warning_errno!(e, "Could not get properties of bearer \"{}\"", b.path))?;
    *b.slot_getall.borrow_mut() = Some(slot);
    Ok(())
}

fn bearer_new_and_initialize(m: &mut Manager, modem: &Rc<Modem>, path: &str) -> Result {
    let b = match bearer_new(modem, path) {
        Err(Errno::EEXIST) => return Ok(()),
        r => r.map_err(|e| log_warning_errno!(e, "Failed to allocate new bearer \"{path}\""))?,
    };
    bearer_initialize(m, &b).inspect_err(|_| bearer_free(&b))
}

fn bearer_properties_changed_handler(m: &mut Manager, message: &BusMessage) -> bool {
    // The modem says which bearers it has, those of the signal may be of one we do not know.
    let Some(b) = message.path().and_then(|path| bearer_get_by_path(m, path)) else {
        return false;
    };
    let _ = if b.slot_getall.borrow().is_some() {
        // What we were about to be told may be outdated.
        bearer_initialize(m, &b)
    } else {
        bearer_get_all_handler(m, message, &b)
    };
    false
}

// Connecting

fn modem_connect_handler(message: &BusMessage, modem: &Modem) {
    modem.slot_connect.take();

    if let Some(e) = message.error() {
        log_error!(
            "Could not connect modem {}: {}",
            modem_name(modem),
            e.bus_error_message()
        );
        modem.reconnect_state.set(ModemReconnectState::Waiting);
        return;
    }
    match message.read::<ObjectPath<'_>>() {
        Err(e) => {
            log_debug_errno!(
                e,
                "Received connection of {} from ModemManager, but bearer not found, ignoring",
                modem_name(modem)
            );
        }
        Ok(path) => log_debug!(
            "ModemManager: {} connected, bearer is at {path}",
            modem_name(modem)
        ),
    }
}

fn append_connect_properties(message: &mut BusMessage, network: &Network) -> Result {
    fn append(message: &mut BusMessage, name: &str, value: impl Encode) -> Result {
        message.append(&DictEntry(name, Variant(value)))
    }
    let strings = [
        ("operator-id", &network.mm_operator_id),
        ("user", &network.mm_user),
        ("password", &network.mm_password),
        ("pin", &network.mm_pin),
    ];

    message.open_container(SD_BUS_TYPE_ARRAY, "{sv}")?;
    if let Some(apn) = &network.mm_apn {
        append(message, "apn", apn)?;
    }
    append(message, "allow-roaming", network.mm_allow_roaming)?;
    if network.mm_allowed_auth != MM_BEARER_ALLOWED_AUTH_UNKNOWN {
        append(message, "allowed-auth", network.mm_allowed_auth)?;
    }
    if network.mm_ip_family != MM_BEARER_IP_FAMILY_NONE {
        append(message, "ip-type", network.mm_ip_family)?;
    }
    for (name, value) in strings {
        if let Some(value) = value {
            append(message, name, value)?;
        }
    }
    message.close_container()
}

/// `bus_call_method_async_props()`
fn modem_call_connect(
    m: &mut Manager,
    modem: &Rc<Modem>,
    network: &Network,
) -> Result<BusSlot<Manager>> {
    let bus = bus(m)?;
    let interface = Some("org.freedesktop.ModemManager1.Modem.Simple");
    let mut message = bus
        .new_method_call(Some(MODEM_MANAGER), &modem.path, interface, "Connect")
        .map_err(bus_log_create_error)?;
    append_connect_properties(&mut message, network).map_err(bus_log_create_error)?;

    let weak = Rc::downgrade(modem);
    let handler = move |_: &mut Manager, message: &BusMessage| {
        if let Some(modem) = weak.upgrade() {
            modem_connect_handler(message, &modem);
        }
    };
    bus_call_async(m, &bus, message, 0, Rc::new(handler))
}

/// Does nothing but log if something is missing. The timer will try again.
fn modem_simple_connect(m: &mut Manager, modem: &Rc<Modem>) {
    if modem.slot_connect.borrow().is_some()
        || modem.reconnect_state.get() != ModemReconnectState::Scheduled
    {
        return;
    }
    let Some(port_name) = modem.port_name.borrow().clone() else {
        return;
    };
    let link = match link_get_by_name(m, &port_name) {
        Ok(link) => link,
        Err(e) => {
            log_debug_errno!(e, "ModemManager: cannot find link for {port_name}");
            return;
        }
    };
    let Some(network) = link.network() else {
        log_debug!("ModemManager: no .network file provided for {port_name}");
        return;
    };
    if network.mm_apn.is_none() {
        log_debug!("ModemManager: not enough simple connect properties provided for {port_name}");
        return;
    }

    log_info!(
        "ModemManager: starting simple connect on {} interface {port_name}",
        modem_name(modem)
    );
    match modem_call_connect(m, modem, &network) {
        Ok(slot) => *modem.slot_connect.borrow_mut() = Some(slot),
        Err(e) => {
            log_warning_errno!(
                e,
                "Could not start modem connection {}, will retry",
                modem_name(modem)
            );
        }
    }
}

fn modem_simple_disconnect(m: &Manager, modem: &Modem) {
    let r = bus(m).and_then(|bus| {
        let interface = Some("org.freedesktop.ModemManager1.Modem.Simple");
        let mut message =
            bus.new_method_call(Some(MODEM_MANAGER), &modem.path, interface, "Disconnect")?;
        // All bearers.
        message.append(&ObjectPath::from("/"))?;
        message.set_expect_reply(false)?;
        bus.send(message)
    });
    if let Err(e) = r {
        log_warning_errno!(e, "Could not disconnect modem {}", modem_name(modem));
    }
}

fn on_periodic_timer(m: &mut Manager, source: SourceId) {
    let modems: Vec<_> = m.modems_by_path.values().cloned().collect();
    for modem in modems {
        // A modem that failed to connect has to wait for this timer, so that wrong options do not make it try all the time. More attempts
        // with those are no help either if the SIM is locked.
        if modem.reconnect_state.get() == ModemReconnectState::Waiting {
            if modem.state.get() == MM_MODEM_STATE_LOCKED {
                continue;
            }
            if modem.state_fail_reason.get() == MM_MODEM_STATE_FAILED_REASON_NONE {
                modem.reconnect_state.set(ModemReconnectState::Scheduled);
            }
        }
        modem_simple_connect(m, &modem);
    }

    let event = &mut m.daemon.event;
    let r = event
        .set_time_relative(source, RECONNECT_TIMEOUT_USEC)
        .and_then(|()| event.set_enabled(source, Enabled::OneShot));
    if let Err(e) = r {
        log_warning_errno!(
            e,
            "ModemManager: Failed to reset periodic timer event source, ignoring"
        );
    }
}

fn setup_periodic_timer(m: &mut Manager) -> Result {
    let event = &mut m.daemon.event;
    let handler = |m: &mut Manager, source, _| {
        on_periodic_timer(m, source);
        Ok(())
    };
    let source = event.add_time_relative(
        libc::CLOCK_MONOTONIC,
        RECONNECT_TIMEOUT_USEC,
        0,
        Rc::new(handler),
    )?;
    event.set_description(source, "modem-periodic-timer-event-source");
    Ok(())
}

/// To be called when the link has another .network file.
pub fn link_modem_reconfigure(m: &mut Manager, link: &Rc<Link>) -> Result {
    if let Some(modem) = link_get_modem(m, link) {
        modem_simple_disconnect(m, &modem);
        if modem.reconnect_state.get() == ModemReconnectState::Waiting
            && modem.state_fail_reason.get() == MM_MODEM_STATE_FAILED_REASON_NONE
        {
            modem.reconnect_state.set(ModemReconnectState::Scheduled);
            modem_simple_connect(m, &modem);
        }
    }
    link_apply_bearer(m, link)
}

// Modems

fn modem_on_state_change(m: &mut Manager, modem: &Rc<Modem>, old_fail_reason: u32) {
    // Somebody takes care of it already, maybe not us. When that ends there is another signal.
    if matches!(
        modem.state.get(),
        MM_MODEM_STATE_CONNECTING | MM_MODEM_STATE_CONNECTED
    ) {
        return;
    }

    let reason = modem.state_fail_reason.get();
    if reason != MM_MODEM_STATE_FAILED_REASON_NONE {
        if reason != old_fail_reason {
            log_error!(
                "ModemManager: cannot schedule reconnect for {}, modem is in failed state: {}",
                modem_name(modem),
                modem_state_failed_reason_str(reason)
            );
            modem.reconnect_state.set(ModemReconnectState::Waiting);
        }
        return;
    }

    if modem.reconnect_state.get() != ModemReconnectState::Scheduled {
        modem.reconnect_state.set(ModemReconnectState::Scheduled);
        modem_simple_connect(m, modem);
    }
}

/// The modem with what its properties say about bearers, for which the manager is needed.
struct ModemProperties {
    modem: Rc<Modem>,
    bearers: Vec<String>,
}

fn modem_map_ports(p: &mut ModemProperties, _: &str, message: &BusMessage) -> Result {
    message
        .enter_container(SD_BUS_TYPE_ARRAY, Some("(su)"))
        .map_err(bus_log_parse_error_debug)?;
    while let Ok(Some((port_name, port_type))) = message.read_next::<(&str, u32)>() {
        if port_type == MM_MODEM_PORT_TYPE_NET {
            *p.modem.port_name.borrow_mut() = Some(port_name.into());
            break;
        }
    }
    message.exit_container().map_err(bus_log_parse_error)
}

macro_rules! map_string {
    ($field:ident) => {
        |p, _, message| {
            let s: &str = message.read()?;
            *p.modem.$field.borrow_mut() = (!s.is_empty()).then(|| s.into());
            Ok(())
        }
    };
}

static MODEM_MAP: &[BusPropertiesMap<ModemProperties>] = &[
    bus_property!("Bearers", "ao", bearers),
    bus_property!("State", "i", => map_cell!(modem.state, BusMessage::read)),
    bus_property!("StateFailedReason", "u", => map_cell!(modem.state_fail_reason, BusMessage::read)),
    bus_property!("Manufacturer", "s", => map_string!(manufacturer)),
    bus_property!("Model", "s", => map_string!(model)),
    bus_property!("Ports", "a(su)", => modem_map_ports),
];

fn modem_map_all_properties(m: &mut Manager, modem: &Rc<Modem>, message: &BusMessage) -> Result {
    let mut p = ModemProperties {
        modem: Rc::clone(modem),
        bearers: Vec::new(),
    };
    let r = bus_message_map_all_properties(message, MODEM_MAP, &mut p);
    for path in &p.bearers {
        log_info!("ModemManager: bearer found at path {path}");
        // Failures were logged.
        let _ = bearer_new_and_initialize(m, modem, path);
    }
    r
}

fn modem_properties_changed_signal(
    m: &mut Manager,
    message: &BusMessage,
    modem: &Rc<Modem>,
) -> Result {
    let parsing =
        |e| log_warning_errno!(e, "Failed while parsing properties of modem {}", modem.path);
    message.skip(Some("s")).map_err(parsing)?;
    let found = bus_message_contains_properties(message, MODEM_MAP).map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to check changed properties of modem {}",
            modem.path
        )
    })?;
    if !found {
        return Ok(());
    }

    message.rewind(true).map_err(|e| {
        log_full_errno_field!(
            LOG_WARNING,
            e,
            "Failed to rewind properties of modem {}",
            modem.path
        )
    })?;
    let old_fail_reason = modem.state_fail_reason.get();
    message.skip(Some("s")).map_err(parsing)?;
    modem_map_all_properties(m, modem, message)
        .map_err(|e| log_warning_errno!(e, "Failed to parse properties of modem {}", modem.path))?;
    modem_on_state_change(m, modem, old_fail_reason);
    Ok(())
}

fn modem_match_properties_changed(m: &mut Manager, modem: &Rc<Modem>) -> Result {
    let path = &modem.path;
    let rule = format!(
        "type='signal',sender='{MODEM_MANAGER}',path='{path}',interface='{PROPERTIES}',member='PropertiesChanged'"
    );
    let (weak, installed) = (Rc::downgrade(modem), Rc::downgrade(modem));
    let slot = bus(m)
        .and_then(|bus| {
            bus_add_match_async(
                m,
                &bus,
                &rule,
                Rc::new(move |m, message| {
                    weak.upgrade().is_some_and(|modem| {
                        modem_properties_changed_signal(m, message, &modem).is_err()
                    })
                }),
                // Not earlier, or we could miss what happens to the connection.
                Some(Rc::new(move |m, _| {
                    if let Some(modem) = installed.upgrade() {
                        modem_on_state_change(m, &modem, MM_MODEM_STATE_FAILED_REASON_UNKNOWN);
                    }
                })),
            )
        })
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to request match for PropertiesChanged for modem {path}"
            )
        })?;
    *modem.slot_propertieschanged.borrow_mut() = Some(slot);
    Ok(())
}

fn modem_add(m: &mut Manager, path: &str, message: &BusMessage) -> Result {
    if modem_get_by_path(m, path).is_some() {
        return message.skip(Some("a{sv}")).map(drop);
    }
    log_info!("ModemManager: modem found at {path}");

    let modem = modem_new(m, path).inspect_err(|e| {
        log_warning_errno_field!(e, "Failed to initialize modem at {path}, ignoring");
    })?;
    modem_match_properties_changed(m, &modem).inspect_err(|e| {
        log_warning_errno_field!(
            e,
            "Failed to match on properties changed at {path}, ignoring"
        );
    })?;
    modem_map_all_properties(m, &modem, message).inspect_err(|e| {
        log_warning_errno_field!(e, "Failed to map properties at {path}, ignoring");
    })
}

fn modem_remove(m: &mut Manager, path: &str) {
    if let Some(modem) = m.modems_by_path.remove(path) {
        log_error!(
            "ModemManager: {} {} removed",
            modem_name(&modem),
            strnull(&modem.port_name)
        );
    }
}

fn enumerate_modems_handler(m: &mut Manager, message: &BusMessage) -> Result {
    if let Some(e) = message.error() {
        log_warning_errno_field!(
            e,
            "Could not get managed objects: {}",
            e.bus_error_message()
        );
        return Ok(());
    }

    message
        .enter_container(SD_BUS_TYPE_ARRAY, Some("{oa{sa{sv}}}"))
        .map_err(bus_log_parse_error_debug)?;
    while let Ok(true) = message.enter_container(SD_BUS_TYPE_DICT_ENTRY, Some("oa{sa{sv}}")) {
        let modem_path: ObjectPath<'_> = message.read().map_err(bus_log_parse_error)?;
        message
            .enter_container(SD_BUS_TYPE_ARRAY, Some("{sa{sv}}"))
            .map_err(bus_log_parse_error)?;
        while let Ok(true) = message.enter_container(SD_BUS_TYPE_DICT_ENTRY, Some("sa{sv}")) {
            let interface_name: &str = message.read().map_err(bus_log_parse_error)?;
            if interface_name == MODEM_INTERFACE {
                modem_add(m, &modem_path, message)
                    .map_err(|e| log_error_errno!(e, "Failed to add modem at {modem_path}"))?;
            } else {
                message.skip(Some("a{sv}")).map_err(bus_log_parse_error)?;
            }
            message.exit_container().map_err(bus_log_parse_error)?;
        }
        message.exit_container().map_err(bus_log_parse_error)?;
        message.exit_container().map_err(bus_log_parse_error)?;
    }
    message.exit_container().map_err(bus_log_parse_error)
}

fn enumerate_modems(m: &mut Manager) -> Result {
    log_debug!("ModemManager: enumerate modems");
    let interface = Some("org.freedesktop.DBus.ObjectManager");
    bus(m)
        .and_then(|bus| {
            let message = bus.new_method_call(
                Some(MODEM_MANAGER),
                MODEM_MANAGER_PATH,
                interface,
                "GetManagedObjects",
            )?;
            let handler = |m: &mut Manager, message: &BusMessage| {
                if let Err(e) = enumerate_modems_handler(m, message) {
                    log_debug_errno!(e, "Failed to process list of modems");
                }
            };
            bus_call_async_floating(m, &bus, message, 0, Rc::new(handler))
        })
        .map_err(|e| log_error_errno!(e, "Could not get managed objects"))
}

/// Like the following ones it returns true, i.e. nobody else gets the message, if it could not be dealt with.
fn interface_add_remove_signal(m: &mut Manager, message: &BusMessage) -> bool {
    m.slot_mm = None;
    if message.member() == Some("InterfacesAdded") {
        log_info!("ModemManager: modem(s) added");
        return enumerate_modems(m).is_err();
    }
    match message.read::<ObjectPath<'_>>() {
        Ok(path) => modem_remove(m, &path),
        Err(_) => return true,
    }
    false
}

fn name_owner_changed_signal(m: &mut Manager, message: &BusMessage) -> bool {
    let (name, _, new_owner): (&str, &str, &str) = match message.read_args() {
        Ok(args) => args,
        Err(e) => {
            bus_log_parse_error(e);
            return false;
        }
    };
    if name != MODEM_MANAGER {
        return false;
    }
    if new_owner.is_empty() {
        log_info!("ModemManager: service is not available");
        m.modems_by_path.clear();
        return false;
    }
    log_info!("ModemManager: service is available");
    enumerate_modems(m).is_err()
}

pub fn manager_match_mm_signals(m: &mut Manager) -> Result {
    let bus = bus(m)?;
    let failed = |e, what| log_error_errno_field!(e, "Failed to request signal for {what}");

    let dbus = Some("org.freedesktop.DBus");
    let (path, member) = (Some("/org/freedesktop/DBus"), Some("NameOwnerChanged"));
    bus_match_signal_async_floating(
        m,
        &bus,
        dbus,
        path,
        dbus,
        member,
        Rc::new(name_owner_changed_signal),
    )
    .map_err(|e| failed(e, "NameOwnerChanged"))?;

    let (path, interface) = (
        Some(MODEM_MANAGER_PATH),
        Some("org.freedesktop.DBus.ObjectManager"),
    );
    for (member, what) in [
        ("InterfacesAdded", "InterfaceAdded"),
        ("InterfacesRemoved", "InterfaceRemoved"),
    ] {
        let (sender, handler) = (Some(MODEM_MANAGER), Rc::new(interface_add_remove_signal));
        bus_match_signal_async_floating(m, &bus, sender, path, interface, Some(member), handler)
            .map_err(|e| failed(e, what))?;
    }

    // For all bearers.
    let rule = "type='signal',sender='org.freedesktop.ModemManager1',\
                path_namespace='/org/freedesktop/ModemManager1/Bearer',\
                interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'";
    bus_add_match_async_floating(
        m,
        &bus,
        rule,
        Rc::new(bearer_properties_changed_handler),
        None,
    )
    .map_err(|e| failed(e, "PropertiesChanged in ModemManager bearers"))
}

fn list_names_handler(m: &mut Manager, message: &BusMessage) {
    m.slot_mm = None;
    match message.read_strv() {
        Err(e) => {
            bus_log_parse_error(e);
        }
        // If it is not there yet a signal will tell when it is.
        Ok(names) if !names.contains(&MODEM_MANAGER) => (),
        Ok(_) => {
            log_info!("ModemManager: service available");
            // Failures were logged.
            let _ = enumerate_modems(m);
        }
    }
}

/// To be called when we are connected to the bus.
pub fn manager_notify_mm_bus_connected(m: &mut Manager) -> Result {
    m.slot_mm = None;
    let dbus = "org.freedesktop.DBus";
    let slot = bus(m)
        .and_then(|bus| {
            let handler = Rc::new(list_names_handler);
            bus_call_method_async(
                m,
                &bus,
                dbus,
                "/org/freedesktop/DBus",
                dbus,
                "ListNames",
                &(),
                handler,
            )
        })
        .map_err(|e| log_warning_errno!(e, "Could not LsitNames"))?;
    m.slot_mm = Some(slot);
    setup_periodic_timer(m).map_err(|e| log_error_errno!(e, "Failed to set up periodic timer"))
}

#[cfg(test)]
#[path = "tests/networkd_wwan_bus.rs"]
mod tests;
