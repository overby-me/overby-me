//! The objects of links below `/org/freedesktop/network1/link`.

use libsystemd_network::dns_domain::{
    DnsLabelFlags, dns_name_is_root, dns_name_is_valid, dns_name_is_valid_or_address,
    dns_name_normalize,
};
use sd_basic::parse_util::parse_ifindex;
use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE, SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::names::{
    BUS_ERROR_LINK_BUSY, BUS_ERROR_UNMANAGED_INTERFACE, SD_BUS_ERROR_INVALID_ARGS,
};
use sd_bus::{BusResult, Error, Message as BusMessage, ObjectContext, Vtable};
use sd_bus_shared::bus_message_util::bus_message_read_dns_servers;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_netlink::linux::IFF_LOOPBACK;
use sd_varlink::json::{FormatFlags, format};

use crate::forward::*;
use crate::networkd_dhcp4::dhcp4_renew;
use crate::networkd_dns::{DnsName, DnsNameSet};
use crate::networkd_json::link_build_json;
use crate::networkd_link::{
    LinkReconfigurationFlag, link_dns_settings_clear, link_get_by_index, link_ntp_settings_clear,
    link_reconfigure_full,
};
use crate::networkd_manager::BusObject;
use crate::networkd_manager_bus::bus_send_changed;
use crate::networkd_speed_meter::link_get_bit_rates;
use crate::networkd_state_file::link_save_and_clean_full;
use crate::prelude::*;

pub const LINK_PATH: &str = "/org/freedesktop/network1/link";
pub const LINK_INTERFACE: &str = "org.freedesktop.network1.Link";

/// A method of a link. The manager has the same ones, with the index of the link as an additional argument in front.
pub type LinkMethodHandler = fn(&mut Manager, &Rc<Link>, &BusMessage) -> BusResult;

fn invalid_args(message: String) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// Replies to a call that something is done which took a while.
pub fn bus_reload_reply(message: &BusMessage) -> ReloadReply {
    let message = message.clone();
    Rc::new(move |_, r| {
        let r = r.map_or_else(
            |e| message.reply_method_errno(e),
            |()| message.reply_method_return(&()),
        );
        if let Err(e) = r {
            log_warning_errno!(e, "Failed to reply for DBus method, ignoring");
        }
    })
}

fn verify_managed_link(link: &Link) -> BusResult {
    if link.flags.get() & IFF_LOOPBACK != 0 {
        return Err(Error::new(
            BUS_ERROR_LINK_BUSY,
            format!("Link {} is loopback device.", link.ifname()),
        ));
    }
    Ok(())
}

fn verify_has_network(link: &Link) -> BusResult {
    if link.network().is_none() {
        return Err(Error::new(
            BUS_ERROR_UNMANAGED_INTERFACE,
            format!(
                "Interface {} is not managed by systemd-networkd",
                link.ifname()
            ),
        ));
    }
    Ok(())
}

/// False if polkit is being asked. The method is called again once that has answered.
fn verify_polkit(
    m: &mut Manager,
    link: &Link,
    message: &BusMessage,
    action: &str,
) -> BusResult<bool> {
    bus_verify_polkit_async(m, message, action, &[("interface", &link.ifname())])
}

fn save_and_reply(m: &mut Manager, link: &Rc<Link>, message: &BusMessage) -> BusResult {
    link_save_and_clean_full(m, link, true)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_ntp_servers(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_managed_link(link)?;
    let ntp = message.read_strv()?;
    if let Some(name) = ntp.iter().find(|name| !dns_name_is_valid_or_address(name)) {
        return Err(invalid_args(format!("Invalid NTP server: {name}")));
    }
    if !verify_polkit(m, link, message, "org.freedesktop.network1.set-ntp-servers")? {
        return Ok(());
    }
    // Unlike with the other lists, none means those of the .network file.
    *link.ntp.borrow_mut() = (!ntp.is_empty()).then(|| ntp.into_iter().map(Into::into).collect());
    save_and_reply(m, link, message)
}

fn bus_link_method_set_dns_servers_internal(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
    extended: bool,
) -> BusResult {
    verify_managed_link(link)?;
    let dns = bus_message_read_dns_servers(message, extended)?;
    if !verify_polkit(m, link, message, "org.freedesktop.network1.set-dns-servers")? {
        return Ok(());
    }
    link.dns_settings.borrow_mut().dns = Some(dns);
    save_and_reply(m, link, message)
}

pub fn bus_link_method_set_dns_servers(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    bus_link_method_set_dns_servers_internal(m, link, message, false)
}

pub fn bus_link_method_set_dns_servers_ex(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    bus_link_method_set_dns_servers_internal(m, link, message, true)
}

pub fn bus_link_method_set_domains(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_managed_link(link)?;

    let (mut search_domains, mut route_domains) = (DnsNameSet::new(), DnsNameSet::new());
    message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sb)"))?;
    while let Some((name, route_only)) = message.read_next::<(&str, bool)>()? {
        let normalized = dns_name_normalize(name, DnsLabelFlags::empty())
            .ok()
            .ok_or_else(|| invalid_args(format!("Invalid search domain {name}")))?;
        if !route_only && dns_name_is_root(name) {
            return Err(invalid_args(
                "Root domain is not suitable as search domain".into(),
            ));
        }
        if route_only {
            &mut route_domains
        } else {
            &mut search_domains
        }
        .insert(DnsName(normalized));
    }
    message.exit_container()?;

    if !verify_polkit(m, link, message, "org.freedesktop.network1.set-domains")? {
        return Ok(());
    }
    // Even empty ones take the place of those of the .network file.
    {
        let mut settings = link.dns_settings.borrow_mut();
        settings.search_domains = Some(search_domains);
        settings.route_domains = Some(route_domains);
    }
    save_and_reply(m, link, message)
}

pub fn bus_link_method_set_default_route(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_managed_link(link)?;
    let b: bool = message.read()?;
    if !verify_polkit(
        m,
        link,
        message,
        "org.freedesktop.network1.set-default-route",
    )? {
        return Ok(());
    }
    if link.dns_settings.borrow_mut().dns_default_route.replace(b) != Some(b) {
        link_save_and_clean_full(m, link, true)?;
    }
    Ok(message.reply_method_return(&())?)
}

/// Nothing is saved if it is the same mode as before.
macro_rules! set_mode {
    ($m:ident, $link:ident, $message:ident, $field:ident, $action:literal, $parse:expr) => {{
        verify_managed_link($link)?;
        let s: &str = $message.read()?;
        let mode = $parse(s)?;
        if !verify_polkit($m, $link, $message, $action)? {
            return Ok(());
        }
        let old = std::mem::replace(&mut $link.dns_settings.borrow_mut().$field, mode);
        if old != mode {
            link_save_and_clean_full($m, $link, true)?;
        }
        Ok($message.reply_method_return(&())?)
    }};
}

fn read_resolve_support(
    s: &str,
    default: ResolveSupport,
    what: &str,
) -> BusResult<Option<ResolveSupport>> {
    if s.is_empty() {
        return Ok(Some(default));
    }
    ResolveSupport::from_string_with_boolean(s, ResolveSupport::Yes)
        .map(Some)
        .ok_or_else(|| invalid_args(format!("Invalid {what} setting: {s}")))
}

pub fn bus_link_method_set_llmnr(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    set_mode!(
        m,
        link,
        message,
        llmnr,
        "org.freedesktop.network1.set-llmnr",
        |s| { read_resolve_support(s, ResolveSupport::Yes, "LLMNR") }
    )
}

pub fn bus_link_method_set_mdns(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    set_mode!(
        m,
        link,
        message,
        mdns,
        "org.freedesktop.network1.set-mdns",
        |s| { read_resolve_support(s, ResolveSupport::No, "MulticastDNS") }
    )
}

pub fn bus_link_method_set_dns_over_tls(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    set_mode!(
        m,
        link,
        message,
        dns_over_tls_mode,
        "org.freedesktop.network1.set-dns-over-tls",
        |s: &str| {
            if s.is_empty() {
                return Ok(None);
            }
            DnsOverTlsMode::from_string_with_boolean(s, DnsOverTlsMode::Yes)
                .map(Some)
                .ok_or_else(|| invalid_args(format!("Invalid DNSOverTLS setting: {s}")))
        }
    )
}

pub fn bus_link_method_set_dnssec(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    set_mode!(
        m,
        link,
        message,
        dnssec_mode,
        "org.freedesktop.network1.set-dnssec",
        |s: &str| {
            if s.is_empty() {
                return Ok(None);
            }
            DnssecMode::from_string_with_boolean(s, DnssecMode::Yes)
                .map(Some)
                .ok_or_else(|| invalid_args(format!("Invalid DNSSEC setting: {s}")))
        }
    )
}

pub fn bus_link_method_set_dnssec_negative_trust_anchors(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_managed_link(link)?;

    let mut ns = DnsNameSet::new();
    for name in message.read_strv()? {
        if !dns_name_is_valid(name) {
            return Err(invalid_args(format!(
                "Invalid negative trust anchor domain: {name}"
            )));
        }
        ns.insert(DnsName(name.into()));
    }
    if !verify_polkit(
        m,
        link,
        message,
        "org.freedesktop.network1.set-dnssec-negative-trust-anchors",
    )? {
        return Ok(());
    }
    // An empty set, too, takes the place of that of the .network file.
    link.dns_settings.borrow_mut().dnssec_negative_trust_anchors = Some(ns);
    save_and_reply(m, link, message)
}

pub fn bus_link_method_revert_ntp(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_managed_link(link)?;
    if !verify_polkit(m, link, message, "org.freedesktop.network1.revert-ntp")? {
        return Ok(());
    }
    link_ntp_settings_clear(link);
    save_and_reply(m, link, message)
}

pub fn bus_link_method_revert_dns(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_managed_link(link)?;
    if !verify_polkit(m, link, message, "org.freedesktop.network1.revert-dns")? {
        return Ok(());
    }
    link_dns_settings_clear(link);
    save_and_reply(m, link, message)
}

/// Has the clients of our DHCP server renew their leases, if there is one.
pub fn link_force_renew(m: &mut Manager, link: &Link) -> Result {
    let server = link.dhcp_server.borrow().clone();
    server
        .filter(|s| s.is_running())
        .map_or(Ok(()), |s| s.forcerenew(m))
}

pub fn bus_link_method_force_renew(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_has_network(link)?;
    if !verify_polkit(m, link, message, "org.freedesktop.network1.forcerenew")? {
        return Ok(());
    }
    link_force_renew(m, link)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_renew(m: &mut Manager, link: &Rc<Link>, message: &BusMessage) -> BusResult {
    verify_has_network(link)?;
    if !verify_polkit(m, link, message, "org.freedesktop.network1.renew")? {
        return Ok(());
    }
    dhcp4_renew(m, link)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_reconfigure(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    if !verify_polkit(m, link, message, "org.freedesktop.network1.reconfigure")? {
        return Ok(());
    }
    let flags = LinkReconfigurationFlag::UNCONDITIONALLY | LinkReconfigurationFlag::CLEANLY;
    if link_reconfigure_full(m, link, flags, Some(bus_reload_reply(message)), None)? {
        return Ok(()); // The reply comes later.
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_describe(
    m: &mut Manager,
    link: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    let v = link_build_json(m, link)
        .map_err(|e| log_link_error_errno!(link, e, "Failed to build JSON data"))?;
    let text = format(&v, FormatFlags::empty())
        .map_err(|e| log_link_error_errno!(link, e, "Failed to format JSON data"))?;
    Ok(message.reply_method_return(&(text,))?)
}

macro_rules! state_property {
    ($field:ident) => {
        |_, o, reply| Ok(reply.append(o.link()?.$field.get().as_str())?)
    };
}

macro_rules! link_method {
    ($handler:expr) => {
        |m, o, message| $handler(m, o.link()?, message)
    };
}

static LINK_VTABLE: Vtable<Manager, BusObject> = Vtable::new(
    0,
    &[
        Vtable::property(
            "OperationalState",
            "s",
            state_property!(operstate),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "CarrierState",
            "s",
            |_, o, reply| Ok(reply.append(&o.link()?.carrier_state.get().map(|s| s.as_str()))?),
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
            |_, o, reply| Ok(reply.append(&o.link()?.online_state.get().map(|s| s.as_str()))?),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "AdministrativeState",
            "s",
            state_property!(state),
            EMITS_CHANGE,
        ),
        Vtable::property(
            "BitRates",
            "(tt)",
            |m, o, reply| Ok(reply.append(&link_get_bit_rates(m, o.link()?))?),
            0,
        ),
        Vtable::method(
            "SetNTP",
            &[("as", "servers")],
            &[],
            link_method!(bus_link_method_set_ntp_servers),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDNS",
            &[("a(iay)", "addresses")],
            &[],
            link_method!(bus_link_method_set_dns_servers),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDNSEx",
            &[("a(iayqs)", "addresses")],
            &[],
            link_method!(bus_link_method_set_dns_servers_ex),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDomains",
            &[("a(sb)", "domains")],
            &[],
            link_method!(bus_link_method_set_domains),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDefaultRoute",
            &[("b", "enable")],
            &[],
            link_method!(bus_link_method_set_default_route),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLLMNR",
            &[("s", "mode")],
            &[],
            link_method!(bus_link_method_set_llmnr),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetMulticastDNS",
            &[("s", "mode")],
            &[],
            link_method!(bus_link_method_set_mdns),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDNSOverTLS",
            &[("s", "mode")],
            &[],
            link_method!(bus_link_method_set_dns_over_tls),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDNSSEC",
            &[("s", "mode")],
            &[],
            link_method!(bus_link_method_set_dnssec),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDNSSECNegativeTrustAnchors",
            &[("as", "names")],
            &[],
            link_method!(bus_link_method_set_dnssec_negative_trust_anchors),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RevertNTP",
            &[],
            &[],
            link_method!(bus_link_method_revert_ntp),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RevertDNS",
            &[],
            &[],
            link_method!(bus_link_method_revert_dns),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Renew",
            &[],
            &[],
            link_method!(bus_link_method_renew),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ForceRenew",
            &[],
            &[],
            link_method!(bus_link_method_force_renew),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Reconfigure",
            &[],
            &[],
            link_method!(bus_link_method_reconfigure),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Describe",
            &[],
            &[("s", "json")],
            link_method!(bus_link_method_describe),
            UNPRIVILEGED,
        ),
    ],
);

pub fn link_bus_path(link: &Link) -> String {
    // It only fails if the prefix is no path.
    bus_path_encode(LINK_PATH, &link.ifindex.to_string()).unwrap_or_default()
}

pub fn link_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.links_by_index
        .values()
        .map(|link| link_bus_path(link))
        .collect())
}

pub fn link_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let Ok(Some(identifier)) = bus_path_decode(c.path, LINK_PATH) else {
        return Ok(None);
    };
    let link = parse_ifindex(&identifier).and_then(|ifindex| link_get_by_index(m, ifindex));
    let has_interface = |link: &Rc<Link>| match c.interface {
        "org.freedesktop.network1.DHCPServer" => link.dhcp_server.borrow().is_some(),
        "org.freedesktop.network1.DHCPv4Client" => link.dhcp_client.borrow().is_some(),
        "org.freedesktop.network1.DHCPv6Client" => link.dhcp6_client.borrow().is_some(),
        _ => true,
    };
    Ok(link.ok().filter(has_interface).map(BusObject::Link))
}

/// `link_send_changed_strv()`
pub fn link_send_changed(m: &mut Manager, link: &Rc<Link>, properties: &[&str]) -> Result {
    bus_send_changed(m, &link_bus_path(link), LINK_INTERFACE, properties)
}

pub const LINK_OBJECT: BusObjectImplementation<Manager, BusObject> = BusObjectImplementation {
    fallback_vtables: &[(&LINK_VTABLE, link_object_find)],
    node_enumerator: Some(link_node_enumerator),
    ..BusObjectImplementation::new(LINK_PATH, LINK_INTERFACE)
};
