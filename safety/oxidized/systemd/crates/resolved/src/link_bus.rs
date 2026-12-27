//! `org.freedesktop.resolve1.Link`: the settings of links that networkd does not manage.

use sd_basic::parse_util::parse_ifindex;
use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::bus_objects::SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED;
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::names::{BUS_ERROR_LINK_BUSY, SD_BUS_ERROR_LIMITS_EXCEEDED};
use sd_bus::{BusResult, Error, ObjectContext, Vtable};
use sd_bus_shared::bus_message_util::bus_message_read_dns_servers;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_dns::dns_domain::{dns_name_is_root, dns_name_is_valid};
use sd_dns::resolve_util::{
    dns_over_tls_mode_from_string, dnssec_mode_from_string, resolve_support_from_string,
};
use sd_dns::resolved_def::{
    SD_RESOLVED_DNS, SD_RESOLVED_LLMNR_IPV4, SD_RESOLVED_LLMNR_IPV6, SD_RESOLVED_MDNS_IPV4,
    SD_RESOLVED_MDNS_IPV6,
};
use sd_netlink::linux::IFF_LOOPBACK;

use crate::bus::{
    append_names, bus_client_log, bus_dns_server_append, bus_dns_servers_append, invalid_args,
    manager_send_changed,
};
use crate::conf::ResolveConfigSource;
use crate::dns_search_domain::{
    DnsSearchDomainType, dns_search_domain_find, dns_search_domain_mark_all,
    dns_search_domain_move_back_and_unmark, dns_search_domain_new, dns_search_domain_unlink_all,
    dns_search_domain_unlink_marked,
};
use crate::dns_server::{
    DnsServerType, dns_server_find, dns_server_mark_all, dns_server_move_back_and_unmark,
    dns_server_new, dns_server_unlink_all, dns_server_unlink_marked,
};
use crate::link::{
    LINK_NEGATIVE_TRUST_ANCHORS_MAX, LINK_SEARCH_DOMAINS_MAX, link_add_rrs, link_allocate_scopes,
    link_dnssec_supported, link_flush_settings, link_get_default_route, link_get_dns_over_tls_mode,
    link_get_dnssec_mode, link_get_llmnr_support, link_get_mdns_support, link_save_user,
    link_set_default_route, link_set_dns_over_tls_mode, link_set_dnssec_mode,
};
use crate::llmnr::manager_llmnr_maybe_stop;
use crate::manager::{BusObject, manager_send_dns_configuration_changed};
use crate::mdns::manager_mdns_maybe_stop;
use crate::prelude::*;
use crate::resolv_conf::manager_write_resolv_conf;

const LINK_PATH: &str = "/org/freedesktop/resolve1/link";

/// A method of a link. The manager has the same ones, with the index of the link as an additional argument in front.
pub type LinkMethodHandler = fn(&mut Manager, &Rc<Link>, &BusMessage) -> BusResult;

/// `a(sb)`
pub(crate) fn append_search_domains(
    reply: &mut BusMessage,
    domains: &List<DnsSearchDomain>,
) -> Result {
    reply.with_container(SD_BUS_TYPE_ARRAY, "(sb)", |reply| {
        domains
            .to_vec()
            .iter()
            .try_for_each(|d| reply.append(&(d.name.as_str(), d.route_only.get())))
    })
}

fn scopes_mask(l: &Link) -> u64 {
    let flag = |scope: &Ptr<DnsScope>, flag| if scope.is_some() { flag } else { 0 };
    flag(&l.unicast_scope, SD_RESOLVED_DNS)
        | flag(&l.llmnr_ipv4_scope, SD_RESOLVED_LLMNR_IPV4)
        | flag(&l.llmnr_ipv6_scope, SD_RESOLVED_LLMNR_IPV6)
        | flag(&l.mdns_ipv4_scope, SD_RESOLVED_MDNS_IPV4)
        | flag(&l.mdns_ipv6_scope, SD_RESOLVED_MDNS_IPV6)
}

fn verify_unmanaged_link(l: &Link) -> BusResult {
    if l.flags.get() & IFF_LOOPBACK != 0 {
        return Err(Error::new(
            BUS_ERROR_LINK_BUSY,
            format!("Link {} is loopback device.", l.ifname()),
        ));
    }
    if l.is_managed.get() {
        return Err(Error::new(
            BUS_ERROR_LINK_BUSY,
            format!("Link {} is managed.", l.ifname()),
        ));
    }
    Ok(())
}

/// False if polkit is being asked. The method is called again once that has answered.
fn verify_polkit(m: &mut Manager, l: &Link, message: &BusMessage, action: &str) -> BusResult<bool> {
    bus_verify_polkit_async(m, message, action, &[("interface", &l.ifname())])
}

fn bus_link_method_set_dns_servers_internal(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
    extended: bool,
) -> BusResult {
    verify_unmanaged_link(l)?;
    let dns = bus_message_read_dns_servers(message, extended)?;
    if !verify_polkit(m, l, message, "org.freedesktop.resolve1.set-dns-servers")? {
        return Ok(());
    }
    bus_client_log(message, "DNS server change");

    let mut changed = false;
    dns_server_mark_all(&l.dns_servers);
    for d in &dns {
        let name = d.server_name.as_deref();
        if let Some(s) = dns_server_find(&l.dns_servers, d.address, d.port, 0, name) {
            dns_server_move_back_and_unmark(m, &s);
            continue;
        }
        let r = dns_server_new(
            m,
            DnsServerType::Link,
            Some(l),
            None,
            d.address,
            d.port,
            0,
            name,
            ResolveConfigSource::Dbus,
        );
        if let Err(e) = r {
            dns_server_unlink_all(m, l.dns_servers.to_vec());
            return Err(e.into());
        }
        changed = true;
    }
    changed |= dns_server_unlink_marked(m, l.dns_servers.to_vec());

    if changed {
        link_allocate_scopes(m, l);

        let _ = link_save_user(m, l);
        let _ = manager_write_resolv_conf(m);
        let _ = manager_send_changed(m, &["DNS"]);
        let _ = manager_send_dns_configuration_changed(m, Some(l), true);

        if dns.is_empty() {
            log_link_info!(l, "Bus client reset DNS server list.");
        } else {
            let list: Vec<String> = dns.iter().map(ToString::to_string).collect();
            log_link_info!(l, "Bus client set DNS server list to: {}", list.join(", "));
        }
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_dns_servers(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    bus_link_method_set_dns_servers_internal(m, l, message, false)
}

pub fn bus_link_method_set_dns_servers_ex(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    bus_link_method_set_dns_servers_internal(m, l, message, true)
}

/// Reads `a(sb)`, and leaves the array to be read once more. Returns the domains as they are to be logged.
fn check_search_domains(message: &BusMessage) -> BusResult<Vec<String>> {
    if !message.enter_container(SD_BUS_TYPE_ARRAY, Some("(sb)"))? {
        return Err(Errno::ENXIO.into());
    }
    let mut names = Vec::new();
    while let Some((name, route_only)) = message.read_next::<(&str, bool)>()? {
        if !dns_name_is_valid(name) {
            return Err(invalid_args(format!("Invalid search domain {name}")));
        }
        if !route_only && dns_name_is_root(name) {
            return Err(invalid_args("Root domain is not suitable as search domain"));
        }
        if names.len() >= LINK_SEARCH_DOMAINS_MAX {
            return Err(Error::new(
                SD_BUS_ERROR_LIMITS_EXCEEDED,
                "Too many search domains per link",
            ));
        }
        names.push(format!("{}{name}", if route_only { "~" } else { "" }));
    }
    message.rewind(false)?;
    Ok(names)
}

/// Makes the domains of the message those of the link. Returns whether they are other ones than before.
fn set_search_domains(m: &mut Manager, l: &Rc<Link>, message: &BusMessage) -> Result<bool> {
    let mut changed = false;
    while let Some((name, route_only)) = message.read_next::<(&str, bool)>()? {
        let d = match dns_search_domain_find(&l.search_domains, name)? {
            Some(d) => {
                dns_search_domain_move_back_and_unmark(m, &d);
                d
            }
            None => {
                let new = |m: &mut Manager| {
                    dns_search_domain_new(m, DnsSearchDomainType::Link, Some(l), None, name)
                };
                let d = match new(m) {
                    Err(Errno::E2BIG) => {
                        dns_search_domain_unlink_marked(m, l.search_domains.to_vec());
                        new(m)?
                    }
                    r => r?,
                };
                changed = true;
                d
            }
        };
        changed |= d.route_only.replace(route_only) != route_only;
    }
    message.exit_container()?;
    Ok(changed)
}

pub fn bus_link_method_set_domains(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_unmanaged_link(l)?;
    let names = check_search_domains(message)?;
    if !verify_polkit(m, l, message, "org.freedesktop.resolve1.set-domains")? {
        return Ok(());
    }
    bus_client_log(message, "dns domains change");

    dns_search_domain_mark_all(&l.search_domains);
    let mut changed = match set_search_domains(m, l, message) {
        Ok(changed) => changed,
        Err(e) => {
            dns_search_domain_unlink_all(m, l.search_domains.to_vec());
            return Err(e.into());
        }
    };
    changed |= dns_search_domain_unlink_marked(m, l.search_domains.to_vec());

    if changed {
        let _ = link_save_user(m, l);
        let _ = manager_write_resolv_conf(m);

        if names.is_empty() {
            log_link_info!(l, "Bus client reset search domain list.");
        } else {
            log_link_info!(
                l,
                "Bus client set search domain list to: {}",
                names.join(", ")
            );
        }
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_default_route(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_unmanaged_link(l)?;
    let b: bool = message.read()?;
    let action = "org.freedesktop.resolve1.set-default-route";
    if !verify_polkit(m, l, message, action)? {
        return Ok(());
    }
    bus_client_log(message, "dns default route change");

    if l.default_route.get() != Some(b) {
        link_set_default_route(m, l, Some(b));
        let _ = link_save_user(m, l);
        let _ = manager_write_resolv_conf(m);

        log_link_info!(
            l,
            "Bus client set default route setting: {}",
            if b { "yes" } else { "no" }
        );
    }
    Ok(message.reply_method_return(&())?)
}

/// An empty string stands for `Ok(None)`.
fn read_mode<T>(
    message: &BusMessage,
    what: &str,
    parse: fn(&str) -> Option<T>,
) -> BusResult<Option<T>> {
    let s: &str = message.read()?;
    if s.is_empty() {
        return Ok(None);
    }
    parse(s)
        .map(Some)
        .ok_or_else(|| invalid_args(format!("Invalid {what} setting: {s}")))
}

pub fn bus_link_method_set_llmnr(m: &mut Manager, l: &Rc<Link>, message: &BusMessage) -> BusResult {
    verify_unmanaged_link(l)?;
    let mode = read_mode(message, "LLMNR", resolve_support_from_string)?;
    let mode = mode.unwrap_or(ResolveSupport::Yes);
    if !verify_polkit(m, l, message, "org.freedesktop.resolve1.set-llmnr")? {
        return Ok(());
    }
    bus_client_log(message, "LLMNR change");

    if l.llmnr_support.replace(mode) != mode {
        link_allocate_scopes(m, l);
        link_add_rrs(m, l, false);

        let _ = link_save_user(m, l);

        manager_llmnr_maybe_stop(m);

        log_link_info!(l, "Bus client set LLMNR setting: {}", mode.as_str());
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_mdns(m: &mut Manager, l: &Rc<Link>, message: &BusMessage) -> BusResult {
    verify_unmanaged_link(l)?;
    let mode = read_mode(message, "MulticastDNS", resolve_support_from_string)?;
    let mode = mode.unwrap_or(ResolveSupport::Yes);
    if !verify_polkit(m, l, message, "org.freedesktop.resolve1.set-mdns")? {
        return Ok(());
    }
    bus_client_log(message, "mDNS change");

    if l.mdns_support.replace(mode) != mode {
        link_allocate_scopes(m, l);
        link_add_rrs(m, l, false);

        let _ = link_save_user(m, l);

        manager_mdns_maybe_stop(m);

        log_link_info!(l, "Bus client set MulticastDNS setting: {}", mode.as_str());
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_dns_over_tls(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_unmanaged_link(l)?;
    let mode = read_mode(message, "DNSOverTLS", dns_over_tls_mode_from_string)?;
    let action = "org.freedesktop.resolve1.set-dns-over-tls";
    if !verify_polkit(m, l, message, action)? {
        return Ok(());
    }
    bus_client_log(message, "D-o-T change");

    if l.dns_over_tls_mode.get() != mode {
        link_set_dns_over_tls_mode(m, l, mode);
        link_allocate_scopes(m, l);

        let _ = link_save_user(m, l);

        log_link_info!(
            l,
            "Bus client set DNSOverTLS setting: {}",
            mode.map_or("default", |mode| mode.as_str())
        );
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_dnssec(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_unmanaged_link(l)?;
    let mode = read_mode(message, "DNSSEC", dnssec_mode_from_string)?;
    if !verify_polkit(m, l, message, "org.freedesktop.resolve1.set-dnssec")? {
        return Ok(());
    }
    bus_client_log(message, "DNSSEC change");

    if l.dnssec_mode.get() != mode {
        link_set_dnssec_mode(m, l, mode);
        link_allocate_scopes(m, l);

        let _ = link_save_user(m, l);

        log_link_info!(
            l,
            "Bus client set DNSSEC setting: {}",
            mode.map_or("default", |mode| mode.as_str())
        );
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_set_dnssec_negative_trust_anchors(
    m: &mut Manager,
    l: &Rc<Link>,
    message: &BusMessage,
) -> BusResult {
    verify_unmanaged_link(l)?;
    let ntas = message.read_strv()?;
    if ntas.len() > LINK_NEGATIVE_TRUST_ANCHORS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many negative trust anchors per link",
        ));
    }
    if let Some(name) = ntas.iter().find(|name| !dns_name_is_valid(name)) {
        return Err(invalid_args(format!(
            "Invalid negative trust anchor domain: {name}"
        )));
    }
    let ns: IndexSet<DnsName> = ntas.iter().map(|name| DnsName::from(*name)).collect();

    let action = "org.freedesktop.resolve1.set-dnssec-negative-trust-anchors";
    if !verify_polkit(m, l, message, action)? {
        return Ok(());
    }
    bus_client_log(message, "DNSSEC NTA change");

    let changed = *l.dnssec_negative_trust_anchors.borrow() != ns;
    if changed {
        l.dnssec_negative_trust_anchors.replace(ns);

        let _ = link_save_user(m, l);

        if ntas.is_empty() {
            log_link_info!(l, "Bus client reset NTA list.");
        } else {
            log_link_info!(l, "Bus client set NTA list to: {}", ntas.join(", "));
        }
    }
    Ok(message.reply_method_return(&())?)
}

pub fn bus_link_method_revert(m: &mut Manager, l: &Rc<Link>, message: &BusMessage) -> BusResult {
    verify_unmanaged_link(l)?;
    if !verify_polkit(m, l, message, "org.freedesktop.resolve1.revert")? {
        return Ok(());
    }
    bus_client_log(message, "revert");

    link_flush_settings(m, l);
    link_allocate_scopes(m, l);
    link_add_rrs(m, l, false);

    let _ = link_save_user(m, l);
    let _ = manager_write_resolv_conf(m);
    let _ = manager_send_changed(m, &["DNS"]);
    let _ = manager_send_dns_configuration_changed(m, Some(l), true);

    manager_llmnr_maybe_stop(m);
    manager_mdns_maybe_stop(m);
    Ok(message.reply_method_return(&())?)
}

fn link_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let Ok(Some(identifier)) = bus_path_decode(c.path, LINK_PATH) else {
        return Ok(None);
    };
    let link = parse_ifindex(&identifier)
        .ok()
        .and_then(|ifindex| m.links.get(&ifindex));
    Ok(link.cloned().map(BusObject::Link))
}

pub fn link_bus_path(link: &Link) -> String {
    // It only fails if the prefix is no path.
    bus_path_encode(LINK_PATH, &link.ifindex.to_string()).unwrap_or_default()
}

fn link_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.links.values().map(|l| link_bus_path(l)).collect())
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
            "ScopesMask",
            "t",
            |_, o, reply| Ok(reply.append(&scopes_mask(o.link()?))?),
            0,
        ),
        Vtable::property(
            "DNS",
            "a(iay)",
            |_, o, reply| {
                let servers = o.link()?.dns_servers.to_vec();
                Ok(bus_dns_servers_append(reply, &servers, false, false)?)
            },
            0,
        ),
        Vtable::property(
            "DNSEx",
            "a(iayqs)",
            |_, o, reply| {
                let servers = o.link()?.dns_servers.to_vec();
                Ok(bus_dns_servers_append(reply, &servers, false, true)?)
            },
            0,
        ),
        Vtable::property(
            "CurrentDNSServer",
            "(iay)",
            |_, o, reply| {
                let s = o.link()?.current_dns_server.get();
                Ok(bus_dns_server_append(reply, s.as_deref(), false, false)?)
            },
            0,
        ),
        Vtable::property(
            "CurrentDNSServerEx",
            "(iayqs)",
            |_, o, reply| {
                let s = o.link()?.current_dns_server.get();
                Ok(bus_dns_server_append(reply, s.as_deref(), false, true)?)
            },
            0,
        ),
        Vtable::property(
            "Domains",
            "a(sb)",
            |_, o, reply| Ok(append_search_domains(reply, &o.link()?.search_domains)?),
            0,
        ),
        Vtable::property(
            "DefaultRoute",
            "b",
            |_, o, reply| Ok(reply.append(&link_get_default_route(o.link()?))?),
            0,
        ),
        Vtable::property(
            "LLMNR",
            "s",
            |m, o, reply| Ok(reply.append(link_get_llmnr_support(m, o.link()?).as_str())?),
            0,
        ),
        Vtable::property(
            "MulticastDNS",
            "s",
            |m, o, reply| Ok(reply.append(link_get_mdns_support(m, o.link()?).as_str())?),
            0,
        ),
        Vtable::property(
            "DNSOverTLS",
            "s",
            |m, o, reply| Ok(reply.append(link_get_dns_over_tls_mode(m, o.link()?).as_str())?),
            0,
        ),
        Vtable::property(
            "DNSSEC",
            "s",
            |m, o, reply| Ok(reply.append(link_get_dnssec_mode(m, o.link()?).as_str())?),
            0,
        ),
        Vtable::property(
            "DNSSECNegativeTrustAnchors",
            "as",
            |_, o, reply| {
                let names = o.link()?.dnssec_negative_trust_anchors.borrow();
                Ok(append_names(reply, &names)?)
            },
            0,
        ),
        Vtable::property(
            "DNSSECSupported",
            "b",
            |m, o, reply| Ok(reply.append(&link_dnssec_supported(m, o.link()?))?),
            0,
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
            "Revert",
            &[],
            &[],
            link_method!(bus_link_method_revert),
            UNPRIVILEGED,
        ),
    ],
);

pub const LINK_OBJECT: BusObjectImplementation<Manager, BusObject> = BusObjectImplementation {
    fallback_vtables: &[(&LINK_VTABLE, link_object_find)],
    node_enumerator: Some(link_node_enumerator),
    ..BusObjectImplementation::new(LINK_PATH, "org.freedesktop.resolve1.Link")
};

#[cfg(test)]
#[path = "tests/link_bus.rs"]
mod tests;
