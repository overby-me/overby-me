//! The DHCPv6 client of a link: addresses, prefixes, and what else is in the lease.

use libsystemd_network::sd_dhcp_duid::{
    SD_DUID_TYPE_EN, SD_DUID_TYPE_LL, SD_DUID_TYPE_LLT, SD_DUID_TYPE_UUID,
};
use libsystemd_network::sd_dhcp6_client::Dhcp6ClientEvent;
use libsystemd_network::sd_dhcp6_protocol::*;
use sd_basic::conf_parser::{
    ConfigParseStringFlags, Disabled, config_parse_bool, config_parse_string,
    config_parse_tristate, config_parse_warn_compat,
};
use sd_basic::hostname_setup::{gethostname_strict, shorten_overlong};
use sd_basic::in_addr_util::{
    in_addr_prefix_from_string, in_addr_prefix_to_string, in6_addr_is_link_local,
};
use sd_basic::string_util::enable_disable;
use sd_basic::{conf_log_errno_field, config_items, string_table};
use sd_netlink::firewall_util::{NFT_SET_PARSE_NETWORK, config_parse_nft_set};
use sd_netlink::linux::IFA_F_NOPREFIXROUTE;

use crate::conf_parser::config_parse_hostname;
use crate::forward::*;
use crate::networkd_address::{
    Address, address_can_update, address_configure_handler_internal, address_get,
    address_get_harder, address_remove_and_cancel, format_lifetime, link_check_addresses_ready,
    link_mark_addresses, link_request_address,
};
use crate::networkd_dhcp_common::*;
use crate::networkd_dhcp_prefix_delegation::{
    config_parse_dhcp_pd_prefix_route_type, dhcp_pd_is_uplink, dhcp6_pd_prefix_acquired,
    dhcp6_pd_prefix_lost,
};
use crate::networkd_dhcp6_bus::dhcp6_client_callback_bus;
use crate::networkd_dns::{
    UseDomains, config_parse_use_domains, link_get_use_dnr, link_get_use_dns, link_get_use_domains,
};
use crate::networkd_link::{
    link_check_ready, link_drop_requests, link_enter_failed, link_has_carrier,
    link_is_ready_to_configure, link_request_stacked_netdevs, link_set_state,
};
use crate::networkd_manager::manager_set_hostname;
use crate::networkd_ndisc::{link_ndisc_enabled, ndisc_start};
use crate::networkd_ntp::link_get_use_ntp;
use crate::networkd_route::route_remove_and_cancel;
use crate::networkd_state_file::link_dirty;
use crate::networkd_util::config_parse_mud_url;
use crate::networkd_wwan::link_dhcp_enabled_by_bearer;
use crate::prelude::*;

string_table! {
    pub enum Dhcp6ClientStartMode {
        No = "no",
        InformationRequest = "information-request",
        Solicit = "solicit",
    }
}

/// What to do without waiting for a router to ask for DHCPv6.
fn link_get_dhcp6_client_start_mode(m: &Manager, link: &Rc<Link>) -> Dhcp6ClientStartMode {
    let Some(network) = link.network() else {
        return Dhcp6ClientStartMode::No;
    };
    network.dhcp6_client_start_mode.unwrap_or_else(|| {
        if dhcp_pd_is_uplink(m, link, link, false) {
            Dhcp6ClientStartMode::Solicit
        } else {
            Dhcp6ClientStartMode::No
        }
    })
}

fn dhcp6_addresses(link: &Link) -> impl Iterator<Item = Rc<Address>> + use<> {
    link.addresses()
        .into_iter()
        .filter(|a| a.source.get() == NetworkConfigSource::Dhcp6)
}

fn dhcp6_remove(m: &mut Manager, link: &Rc<Link>, only_marked: bool) -> Result {
    if !only_marked {
        link.dhcp6_configured.set(false);
    }

    let mut ret = Ok(());
    // The routes for delegated prefixes do not have an interface.
    for route in m.routes() {
        if route.source.get() == NetworkConfigSource::Dhcp6 && (!only_marked || route.is_marked()) {
            ret = ret.and(route_remove_and_cancel(m, &route));
        }
    }
    for address in dhcp6_addresses(link).filter(|a| !only_marked || a.is_marked()) {
        ret = ret.and(address_remove_and_cancel(m, &address, link));
    }
    if !only_marked {
        // The lease is lost or the client was stopped, hence nothing that is still pending is wanted.
        ret = ret.and(link_drop_requests(
            m,
            link,
            Some(NetworkConfigSource::Dhcp6),
        ));
    }
    ret
}

fn dhcp6_address_ready_callback(m: &mut Manager, link: &Rc<Link>, _: &Rc<Address>) -> Result {
    dhcp6_addresses(link).for_each(|a| a.callback.set(None));
    dhcp6_check_ready(m, link)
}

pub fn dhcp6_check_ready(m: &mut Manager, link: &Rc<Link>) -> Result {
    if link.dhcp6_messages.get() > 0 {
        log_link_debug!(
            link,
            "dhcp6_check_ready(): DHCPv6 addresses and routes are not set."
        );
        return Ok(());
    }

    if link.network().is_some_and(|n| n.dhcp6_use_address)
        && link
            .dhcp6_lease
            .borrow()
            .as_ref()
            .is_some_and(|l| l.has_address())
        && !link_check_addresses_ready(link, NetworkConfigSource::Dhcp6)
    {
        dhcp6_addresses(link).for_each(|a| a.callback.set(Some(dhcp6_address_ready_callback)));
        log_link_debug!(link, "dhcp6_check_ready(): no DHCPv6 address is ready.");
        return Ok(());
    }

    link.dhcp6_configured.set(true);
    log_link_debug!(link, "DHCPv6 addresses and routes set.");

    dhcp6_remove(m, link, true)?;
    link_request_stacked_netdevs(m, link, Some(NetDevLocalAddressType::Dhcp6))?;
    link_check_ready(m, link);
    Ok(())
}

fn dhcp6_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)?
        && dhcp6_check_ready(m, link).is_err()
    {
        link_enter_failed(m, link);
    }
    Ok(())
}

/// Logs the address, and returns whether it can be configured. What was logged before is not repeated above the debug level.
fn verify_dhcp6_address(m: &Manager, link: &Rc<Link>, address: &Address) -> bool {
    let to_string = |a: &Address| in_addr_prefix_to_string(a.in_addr, a.prefixlen.get().into());
    let pretty = format!(
        "DHCPv6 address {} (valid {}, preferred {})",
        to_string(address),
        format_lifetime(address.lifetime_valid_usec.get()),
        format_lifetime(address.lifetime_preferred_usec.get())
    );

    let existing = address_get_harder(m, link, address);
    let Some(existing) = existing
        .as_ref()
        .filter(|e| !address_can_update(link, e, address))
    else {
        log_link_full!(
            link,
            if existing.is_some() {
                LOG_DEBUG
            } else {
                LOG_INFO
            },
            "{pretty}"
        );
        return true;
    };

    let (by_ndisc, hint) = if existing.source.get() == NetworkConfigSource::NDisc {
        (
            " assigned by NDisc",
            "\nHint: use IPv6Token= setting to change the address generated by NDisc or set UseAutonomousPrefix=no.",
        )
    } else {
        ("", "")
    };
    let known = existing.also_requested_by_dhcp6.replace(true);
    log_link_full!(
        link,
        if known { LOG_DEBUG } else { LOG_WARNING },
        "Ignoring {pretty} which conflicts with {}{by_ndisc}.{hint}",
        to_string(existing)
    );
    false
}

fn dhcp6_request_address(
    m: &mut Manager,
    link: &Rc<Link>,
    server_address: Ipv6Addr,
    ip6_addr: Ipv6Addr,
    lifetime_preferred_usec: Usec,
    lifetime_valid_usec: Usec,
) -> Result {
    let addr = Address {
        source: Cell::new(NetworkConfigSource::Dhcp6),
        provider: Cell::new(Some(server_address.into())),
        flags: Cell::new(IFA_F_NOPREFIXROUTE),
        lifetime_preferred_usec: Cell::new(lifetime_preferred_usec),
        lifetime_valid_usec: Cell::new(lifetime_valid_usec),
        netlabel: RefCell::new(link.network().and_then(|n| n.dhcp6_netlabel.clone())),
        ..Address::new(ip6_addr.into(), 128)
    };
    if !verify_dhcp6_address(m, link, &addr) {
        return Ok(());
    }

    match address_get(link, &addr) {
        None => link.dhcp6_configured.set(false),
        Some(existing) => existing.unmark(),
    }
    link_request_address(
        m,
        link,
        &addr,
        Some(&link.dhcp6_messages),
        Some(dhcp6_address_handler),
    )
    .map(drop)
    .map_err(|e| log_link_error_errno!(link, e, "Failed to request DHCPv6 address {ip6_addr}/128"))
}

fn dhcp6_address_acquired(m: &mut Manager, link: &Rc<Link>, lease: &Dhcp6Lease) -> Result {
    if !link.network().is_some_and(|n| n.dhcp6_use_address) {
        return Ok(());
    }
    let server_address = lease.get_server_address();
    for a in lease.addresses() {
        let (preferred, valid) = lease.get_lifetime_timestamp(a, libc::CLOCK_BOOTTIME)?;
        dhcp6_request_address(m, link, server_address, a.address, preferred, valid)?;
    }
    Ok(())
}

fn dhcp6_request_hostname(m: &mut Manager, link: &Rc<Link>, lease: &Dhcp6Lease) -> Result {
    if !link.network().is_some_and(|n| n.dhcp6_use_hostname) {
        return Ok(());
    }
    let dhcpname = match lease.get_fqdn() {
        Err(Errno::ENODATA) => return Ok(()),
        r => r?,
    };

    let (hostname, shortened) = shorten_overlong(dhcpname).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Unable to shorten overlong DHCP hostname '{dhcpname}'"
        )
    })?;
    if shortened {
        log_link_notice!(
            link,
            "Overlong DHCP hostname received, shortened from '{dhcpname}' to '{hostname}'"
        );
    }

    if let Err(e) = manager_set_hostname(m, Some(&hostname)) {
        log_link_warning_errno!(
            link,
            e,
            "Failed to set transient hostname to '{hostname}', ignoring"
        );
    }
    Ok(())
}

fn dhcp6_client_get_lease(client: &Dhcp6Client, link: &Link) -> Result<Rc<Dhcp6Lease>> {
    client
        .get_lease()
        .map_err(|e| log_link_error_errno!(link, e, "Failed to get DHCPv6 lease"))
}

fn dhcp6_lease_ip_acquired(m: &mut Manager, client: &Dhcp6Client, link: &Rc<Link>) -> Result {
    link_mark_addresses(link, NetworkConfigSource::Dhcp6);

    let lease = dhcp6_client_get_lease(client, link)?;
    let lease_old = link.dhcp6_lease.replace(Some(Rc::clone(&lease)));

    dhcp6_request_hostname(m, link, &lease)?;
    dhcp6_address_acquired(m, link, &lease)?;

    if lease.has_pd_prefix() {
        dhcp6_pd_prefix_acquired(m, link)?;
    } else if lease_old.is_some_and(|l| l.has_pd_prefix()) {
        dhcp6_pd_prefix_lost(m, link);
    }

    if link.dhcp6_messages.get() == 0 {
        link.dhcp6_configured.set(true);
        dhcp6_remove(m, link, true)?;
    } else {
        log_link_debug!(link, "Setting DHCPv6 addresses and routes");
    }

    if !link.dhcp6_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
    }
    link_check_ready(m, link);
    Ok(())
}

fn dhcp6_lease_information_acquired(
    m: &mut Manager,
    client: &Dhcp6Client,
    link: &Rc<Link>,
) -> Result {
    let lease = dhcp6_client_get_lease(client, link)?;
    link.dhcp6_lease.replace(Some(lease));
    link_dirty(m, link);
    Ok(())
}

fn dhcp6_lease_lost(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(lease) = link.dhcp6_lease.borrow().clone() else {
        return Ok(());
    };

    log_link_info!(link, "DHCPv6 lease lost");
    if lease.has_pd_prefix() {
        dhcp6_pd_prefix_lost(m, link);
    }
    link.dhcp6_lease.take();
    dhcp6_remove(m, link, false)
}

fn dhcp6_handler(m: &mut Manager, client: &Dhcp6Client, event: Dhcp6ClientEvent, link: &Rc<Link>) {
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return;
    }
    let r = match event {
        Dhcp6ClientEvent::Stop | Dhcp6ClientEvent::ResendExpire | Dhcp6ClientEvent::RetransMax => {
            dhcp6_lease_lost(m, link)
        }
        Dhcp6ClientEvent::IpAcquire => dhcp6_lease_ip_acquired(m, client, link),
        Dhcp6ClientEvent::InformationRequest => dhcp6_lease_information_acquired(m, client, link),
        Dhcp6ClientEvent::Error(e) => {
            log_link_warning_errno!(link, e, "DHCPv6 error, ignoring");
            Ok(())
        }
    };
    if r.is_err() {
        link_enter_failed(m, link);
    }
}

/// Called when a router says that there is DHCPv6. There has to be a link-local address.
pub fn dhcp6_start_on_ra(m: &mut Manager, link: &Rc<Link>, information_request: bool) -> Result {
    let client = link.dhcp6_client.borrow().clone().ok_or(Errno::EINVAL)?;

    if link_get_dhcp6_client_start_mode(m, link) != Dhcp6ClientStartMode::No {
        // The client is already running, in the mode that is configured.
        return Ok(());
    }

    if client.is_running() {
        let inf_req = client.get_information_request();
        if inf_req == information_request {
            return Ok(());
        }
        if !inf_req {
            log_link_debug!(
                link,
                "The DHCPv6 client is already running in the managed mode, refusing to start the client in the \
                 information requesting mode."
            );
            return Ok(());
        }
        log_link_debug!(
            link,
            "The DHCPv6 client is running in the information requesting mode. Restarting the client in the managed mode."
        );
        client.stop(m);
    } else {
        client.set_local_address(link.ipv6ll_address.get())?;
    }

    client.set_information_request(information_request)?;
    client.start(m)
}

/// Returns whether the client was started.
pub fn dhcp6_start(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    let Some(client) = link.dhcp6_client.borrow().clone() else {
        return Ok(false);
    };
    if !link_dhcp6_enabled(m, link)
        || !link_dhcp_enabled_by_bearer(m, link, AF_INET6)
        || !link_has_carrier(link)
        || client.is_running()
    {
        return Ok(false);
    }

    let ipv6ll_address = link.ipv6ll_address.get();
    if !in6_addr_is_link_local(ipv6ll_address) {
        log_link_debug!(
            link,
            "IPv6 link-local address is not set, delaying to start DHCPv6 client."
        );
        return Ok(false);
    }
    client.set_local_address(ipv6ll_address)?;

    let start_mode = link_get_dhcp6_client_start_mode(m, link);
    if start_mode == Dhcp6ClientStartMode::No {
        return Ok(false);
    }
    client.set_information_request(start_mode == Dhcp6ClientStartMode::InformationRequest)?;
    client.start(m)?;
    Ok(true)
}

fn dhcp6_set_hostname(client: &Dhcp6Client, link: &Link, network: &Network) -> Result {
    let configured = network.dhcp6_hostname.as_deref();
    let kernel_hostname = if network.dhcp6_send_hostname && configured.is_none() {
        match gethostname_strict() {
            Ok(hostname) => Some(hostname),
            // It is not set, or "localhost".
            Err(Errno::ENXIO) => None,
            Err(e) => {
                return Err(log_link_debug_errno!(
                    link,
                    e,
                    "DHCPv6 CLIENT: Failed to get hostname"
                ));
            }
        }
    } else {
        None
    };
    let hn = if network.dhcp6_send_hostname {
        configured.or(kernel_hostname.as_deref())
    } else {
        None
    };

    match client.set_fqdn(hn) {
        Err(e @ Errno::EINVAL) if kernel_hostname.is_some() => {
            log_link_debug_errno!(
                link,
                e,
                "DHCPv6 CLIENT: Failed to set hostname from kernel hostname, ignoring"
            );
            Ok(())
        }
        r => r
            .map(drop)
            .map_err(|e| log_link_debug_errno!(link, e, "DHCPv6 CLIENT: Failed to set hostname")),
    }
}

fn dhcp6_set_identifier(m: &Manager, link: &Link, client: &Dhcp6Client) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    client.set_mac(link.hw_addr.borrow().bytes(), link.iftype)?;
    if network.dhcp6_iaid_set {
        client.set_iaid(network.dhcp6_iaid)?;
    }

    let duid = link_get_duid(m, link, AF_INET6);
    let duid_type = duid.duid_type.ok_or(Errno::EINVAL)?;
    if !duid.raw_data.is_empty() {
        return client.set_duid_raw(duid_type, &duid.raw_data);
    }
    match duid_type {
        SD_DUID_TYPE_LLT => client.set_duid_llt(duid.llt_time),
        SD_DUID_TYPE_LL => client.set_duid_ll(),
        SD_DUID_TYPE_EN => client.set_duid_en(),
        SD_DUID_TYPE_UUID => client.set_duid_uuid(),
        _ => client.set_duid_raw(duid_type, &[]),
    }
}

fn dhcp6_request_configured_options(
    m: &Manager,
    client: &Dhcp6Client,
    link: &Link,
    network: &Network,
) -> Result {
    let request = |option: u16, what: &str| {
        client
            .set_request_option(option)
            .map_err(|e| log_link_debug_errno!(link, e, "DHCPv6 CLIENT: Failed to request {what}"))
    };
    let source = NetworkConfigSource::Dhcp6;

    if link_get_use_dns(link, source) {
        request(SD_DHCP6_OPTION_DNS_SERVER, "DNS servers")?;
    }
    if link_get_use_domains(m, link, source) != UseDomains::No {
        request(SD_DHCP6_OPTION_DOMAIN, "domains")?;
    }
    if link_get_use_dnr(link, source) {
        request(SD_DHCP6_OPTION_V6_DNR, "DNR")?;
    }
    if network.dhcp6_use_captive_portal {
        request(SD_DHCP6_OPTION_CAPTIVE_PORTAL, "captive portal")?;
    }
    if link_get_use_ntp(link, source) {
        request(SD_DHCP6_OPTION_NTP_SERVER, "NTP servers")?;
        // For servers that do not know the former.
        request(SD_DHCP6_OPTION_SNTP_SERVER, "SNTP servers")?;
    }
    if network.dhcp6_use_sip {
        request(SD_DHCP6_OPTION_SIP_SERVER_ADDRESS, "SIP servers")?;
        request(
            SD_DHCP6_OPTION_SIP_SERVER_DOMAIN_NAME,
            "SIP server domain names",
        )?;
    }

    for option in &network.dhcp6_request_options {
        match u16::try_from(*option)
            .ok()
            .ok_or(Errno::ERANGE)
            .and_then(|o| client.set_request_option(o))
        {
            Ok(()) => {}
            Err(Errno::EEXIST) => log_link_debug!(
                link,
                "DHCPv6 CLIENT: Failed to set request flag for '{option}' already exists, ignoring."
            ),
            Err(e) => {
                return Err(log_link_debug_errno!(
                    link,
                    e,
                    "DHCPv6 CLIENT: Failed to set request flag for '{option}'"
                ));
            }
        }
    }
    Ok(())
}

fn dhcp6_configure(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    let failed = |what: &'static str| {
        move |e| log_link_debug_errno!(link, e, "DHCPv6 CLIENT: Failed to {what}")
    };
    let ignore_existing = |r: Result| if r == Err(Errno::EEXIST) { Ok(()) } else { r };

    if link.dhcp6_client.borrow().is_some() {
        log_link_debug!(link, "DHCPv6 client is already configured.");
        return Err(Errno::EBUSY);
    }

    let client = Dhcp6Client::new();
    client.attach_event(0).map_err(failed("attach event"))?;
    client.attach_device(link.dev.borrow().clone());
    dhcp6_set_identifier(m, link, &client).map_err(failed("set identifier"))?;

    for option in network.dhcp6_client_send_options.values() {
        ignore_existing(client.add_option(&Rc::new(option.clone())))
            .map_err(failed("set option"))?;
    }

    dhcp6_set_hostname(&client, link, &network)?;
    client
        .set_ifindex(link.ifindex)
        .map_err(failed("set ifindex"))?;

    if let Some(url) = &network.dhcp6_mudurl {
        client
            .set_request_mud_url(url)
            .map_err(failed("set MUD URL"))?;
    }
    dhcp6_request_configured_options(m, &client, link, &network)?;
    if !network.dhcp6_user_class.is_empty() {
        client
            .set_request_user_class(&network.dhcp6_user_class)
            .map_err(failed("set user class"))?;
    }
    if !network.dhcp6_vendor_class.is_empty() {
        client
            .set_request_vendor_class(&network.dhcp6_vendor_class)
            .map_err(failed("set vendor class"))?;
    }
    for option in network.dhcp6_client_send_vendor_options.values() {
        ignore_existing(client.add_vendor_option(Some(&Rc::new(option.clone()))))
            .map_err(failed("set vendor option"))?;
    }

    let weak = Rc::downgrade(link);
    client.set_callback(Some(Rc::new(move |m: &mut Manager, client: &_, event| {
        if let Some(link) = weak.upgrade() {
            dhcp6_handler(m, client, event, &link);
        }
    })));
    let weak = Rc::downgrade(link);
    client.set_state_callback(Some(Rc::new(move |m: &mut Manager, _: &_, _| {
        if let Some(link) = weak.upgrade() {
            dhcp6_client_callback_bus(m, &link);
        }
    })));

    let (use_pd_prefix, use_address) = (network.dhcp6_use_pd_prefix, network.dhcp6_use_address);
    client.set_prefix_delegation(use_pd_prefix).map_err(|e| {
        let what = enable_disable(use_pd_prefix);
        log_link_debug_errno!(
            link,
            e,
            "DHCPv6 CLIENT: Failed to {what} requesting prefixes to be delegated"
        )
    })?;
    // The client may be started in solicit mode, for which it has to request something.
    client
        .set_address_request(!use_pd_prefix || use_address)
        .map_err(|e| {
            let what = enable_disable(use_address);
            log_link_debug_errno!(
                link,
                e,
                "DHCPv6 CLIENT: Failed to {what} requesting address"
            )
        })?;
    if network.dhcp6_pd_prefix_length > 0 {
        client
            .set_prefix_delegation_hint(
                network.dhcp6_pd_prefix_length,
                Some(network.dhcp6_pd_prefix_hint),
            )
            .map_err(failed("set prefix delegation hint"))?;
    }
    client
        .set_rapid_commit(network.dhcp6_use_rapid_commit)
        .map_err(|e| {
            let what = enable_disable(network.dhcp6_use_rapid_commit);
            log_link_debug_errno!(link, e, "DHCPv6 CLIENT: Failed to {what} rapid commit")
        })?;
    client.set_send_release(network.dhcp6_send_release);

    *link.dhcp6_client.borrow_mut() = Some(client);
    Ok(())
}

pub fn dhcp6_update_mac(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(client) = link.dhcp6_client.borrow().clone() else {
        return Ok(());
    };

    let restart = client.is_running();
    if restart {
        client.stop(m);
    }
    dhcp6_set_identifier(m, link, &client)?;
    if restart {
        client
            .start(m)
            .map_err(|e| log_link_warning_errno!(link, e, "Could not restart DHCPv6 client"))?;
    }
    Ok(())
}

fn dhcp6_process_request(m: &mut Manager, _: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    if !link_is_ready_to_configure(m, link, false) {
        return Ok(false);
    }
    let duid = link_get_duid(m, link, AF_INET6);
    if !dhcp_configure_duid(m, link, &duid)? {
        return Ok(false);
    }

    dhcp6_configure(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure DHCPv6 client"))?;
    ndisc_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start IPv6 Router Discovery"))?;
    let started = dhcp6_start(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCPv6 client"))?;

    log_link_debug!(
        link,
        "DHCPv6 client is configured{}.",
        if started {
            ", acquiring DHCPv6 lease"
        } else {
            ""
        }
    );
    Ok(true)
}

pub fn link_request_dhcp6_client(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !link_dhcp6_enabled(m, link) && !link_ndisc_enabled(m, link) {
        return Ok(());
    }
    if link.dhcp6_client.borrow().is_some() {
        return Ok(());
    }

    link_queue_request(m, link, RequestType::Dhcp6Client, dhcp6_process_request).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to request configuring of the DHCPv6 client"
        )
    })?;
    log_link_debug!(link, "Requested configuring of the DHCPv6 client.");
    Ok(())
}

/// `network` is the previous one.
pub fn link_drop_dhcp6_config(
    m: &mut Manager,
    link: &Rc<Link>,
    network: Option<&Rc<Network>>,
) -> Result {
    if network.is_some_and(|n| {
        link.network()
            .is_some_and(|current| Rc::ptr_eq(n, &current))
    }) {
        return Ok(());
    }

    let mut ret = Ok(());
    if !link_dhcp6_enabled(m, link) {
        let client = link.dhcp6_client.borrow().clone();
        if let Some(client) = client {
            client.stop(m);
        }
        ret = dhcp6_remove(m, link, false);
    }

    // Even if it is still enabled, its settings may be different now. The lease is kept until there is a new one.
    let client = link.dhcp6_client.take();
    if let Some(client) = client {
        client.free(m);
    }
    ret
}

/// Appends to a state file.
pub fn link_serialize_dhcp6_client(link: &Link, f: &mut String) -> Result {
    let Some(client) = link.dhcp6_client.borrow().clone() else {
        return Ok(());
    };
    if let Ok(iaid) = client.get_iaid() {
        f.push_str(&format!("DHCP6_CLIENT_IAID={iaid:#x}\n"));
    }
    if let Ok(duid) = client.get_duid_as_string() {
        f.push_str(&format!("DHCP6_CLIENT_DUID={duid}\n"));
    }
    Ok(())
}

fn config_parse_dhcp6_pd_prefix_hint(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    let r = in_addr_prefix_from_string(rvalue, AF_INET6).map(|p| (p.address, p.prefixlen));
    let Ok((IpAddr::V6(hint), prefixlen)) = r else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            r,
            "Failed to parse {lvalue}={rvalue}, ignoring assignment."
        );
        return Ok(false);
    };
    if prefixlen == 0 {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid prefix length in {lvalue}={rvalue}, ignoring assignment."
        );
        return Ok(false);
    }
    network.dhcp6_pd_prefix_hint = hint;
    network.dhcp6_pd_prefix_length = prefixlen;
    Ok(true)
}

fn config_parse_dhcp6_client_start_mode(
    c: &ParseContext<'_>,
    mode: &mut Option<Dhcp6ClientStartMode>,
) -> Result<bool> {
    sd_basic::conf_parser::config_parse_enum(c, mode, |s| {
        Dhcp6ClientStartMode::from_string(s).map(Some)
    })
}

config_items! {
    pub fn network_items(n: &mut Network) {
        "DHCPv6.UseAddress": config_parse_bool => n.dhcp6_use_address;
        "DHCPv6.UseDelegatedPrefix": config_parse_bool => n.dhcp6_use_pd_prefix;
        "DHCPv6.UseDNS": config_parse_tristate => n.dhcp6_use_dns;
        "DHCPv6.UseDNR": config_parse_tristate => n.dhcp6_use_dnr;
        "DHCPv6.UseHostname": config_parse_bool => n.dhcp6_use_hostname;
        "DHCPv6.UseDomains": config_parse_use_domains => n.dhcp6_use_domains;
        "DHCPv6.UseNTP": config_parse_tristate => n.dhcp6_use_ntp;
        "DHCPv6.UseSIP": config_parse_bool => n.dhcp6_use_sip;
        "DHCPv6.UseCaptivePortal": config_parse_bool => n.dhcp6_use_captive_portal;
        "DHCPv6.MUDURL": config_parse_mud_url => n.dhcp6_mudurl;
        "DHCPv6.SendHostname": config_parse_dhcp_send_hostname, AF_INET6;
        "DHCPv6.Hostname": config_parse_hostname => n.dhcp6_hostname;
        "DHCPv6.RequestOptions": config_parse_dhcp_request_options, AF_INET6;
        "DHCPv6.UserClass": config_parse_dhcp6_user_or_vendor_class => n.dhcp6_user_class;
        "DHCPv6.VendorClass": config_parse_dhcp6_user_or_vendor_class => n.dhcp6_vendor_class;
        "DHCPv6.SendVendorOption": config_parse_dhcp6_send_option => n.dhcp6_client_send_vendor_options;
        "DHCPv6.PrefixDelegationHint": config_parse_dhcp6_pd_prefix_hint;
        "DHCPv6.UnassignedSubnetPolicy": config_parse_dhcp_pd_prefix_route_type => n.dhcp6_pd_prefix_route_type;
        "DHCPv6.WithoutRA": config_parse_dhcp6_client_start_mode => n.dhcp6_client_start_mode;
        "DHCPv6.SendOption": config_parse_dhcp6_send_option => n.dhcp6_client_send_options;
        "DHCPv6.IAID": config_parse_iaid, AF_INET6;
        "DHCPv6.DUIDType": config_parse_duid_type => n.dhcp6_duid;
        "DHCPv6.DUIDRawData": config_parse_duid_rawdata => n.dhcp6_duid;
        "DHCPv6.RapidCommit": config_parse_bool => n.dhcp6_use_rapid_commit;
        "DHCPv6.NetLabel": config_parse_string, ConfigParseStringFlags::SAFE.bits() => n.dhcp6_netlabel;
        "DHCPv6.SendRelease": config_parse_bool => n.dhcp6_send_release;
        "DHCPv6.NFTSet": config_parse_nft_set, NFT_SET_PARSE_NETWORK => n.dhcp6_nft_set_context;
        "DHCPv6.RouteTable": config_parse_dhcp_or_ra_route_table, NetworkConfigSource::Dhcp6 as i32;
        "DHCPv6.RouteMetric": config_parse_ndisc_route_metric, AF_INET6;
        "DHCPv6.ForceDHCPv6PDOtherInformation": config_parse_warn_compat, Disabled::Legacy as i32;
    }
}

#[cfg(test)]
#[path = "tests/networkd_dhcp6.rs"]
mod tests;
