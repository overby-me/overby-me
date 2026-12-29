//! The DHCPv4 server of a link: DHCPServer= and [DHCPServer].

use std::fs::File;
use std::io::BufReader;
use std::os::fd::{AsFd, BorrowedFd};

use libsystemd_network::dhcp_protocol::MIN_V6ONLY_WAIT_USEC;
use libsystemd_network::network_common::network_test_mode_enabled;
use libsystemd_network::sd_dhcp_lease::DhcpLeaseServerType;
use libsystemd_network::sd_dhcp_server_lease::dhcp_server_leases_file_get_server_address;
use sd_basic::conf_parser::{
    ConfigParseStringFlags, Disabled, by_section_find_unused_line, config_parse_bool,
    config_parse_enum, config_parse_in_addr_non_null, config_parse_sec, config_parse_string,
    config_parse_timezone, config_parse_uint32, config_parse_warn_compat,
};
use sd_basic::errno::{errno_of, strerror};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::hostname_setup::{GetHostnameFlags, gethostname_full};
use sd_basic::in_addr_util::{
    in_addr_from_string, in_addr_is_link_local, in_addr_is_localhost, in_addr_prefix_from_string,
    in4_addr_is_non_local,
};
use sd_basic::socket_netlink::in_addr_ifindex_name_from_string_auto;
use sd_basic::string_util::first_word;
use sd_basic::time::{get_timezone, parse_sec};
use sd_basic::{conf_log_errno_field, config_items, log_warning_errno_field, string_table};
use sd_shared::dns_domain::{DnsLabelFlags, dns_label_unescape};

use crate::conf_parser::config_parse_dns_name;
use crate::forward::*;
use crate::networkd_address::{Address, address_get, address_is_ready, address_section_verify};
use crate::networkd_dhcp_common::{
    UPLINK_INDEX_AUTO, config_parse_dhcp_option, config_parse_dhcp_option_tlv, config_parse_uplink,
};
use crate::networkd_dhcp_relay::{DhcpRelayInterfaceMode, as_ipv4};
use crate::networkd_dhcp_server_bus::dhcp_server_callback;
use crate::networkd_dns::link_get_use_dns;
use crate::networkd_link::{
    link_get_by_index, link_get_by_name, link_has_carrier, link_is_ready_to_configure,
};
use crate::networkd_network::NetworkDhcpServerEmitAddress;
use crate::networkd_ntp::link_get_use_ntp;
use crate::networkd_resolve_hook::manager_notify_hook_filters;
use crate::networkd_route_util::manager_find_uplink;
use crate::prelude::*;

/// Written by systemd-resolved, with all servers that it knows of.
const PRIVATE_UPLINK_RESOLV_CONF: &str = "/run/systemd/resolve/resolv.conf";

string_table! {
    pub enum DhcpServerPersistLeases {
        No = "no",
        Yes = "yes",
        Runtime = "runtime",
    }
}

pub fn dhcp_lease_server_type_to_string(what: DhcpLeaseServerType) -> &'static str {
    match what {
        DhcpLeaseServerType::Dns => "DNS servers",
        DhcpLeaseServerType::Ntp => "NTP servers",
        DhcpLeaseServerType::Sip => "SIP servers",
        DhcpLeaseServerType::Pop3 => "POP3 servers",
        DhcpLeaseServerType::Smtp => "SMTP servers",
        DhcpLeaseServerType::Lpr => "LPR servers",
    }
}

fn link_dhcp4_server_enabled(link: &Link) -> bool {
    link.flags.get() & libc::IFF_LOOPBACK as u32 == 0
        && link.iftype != libc::ARPHRD_CAN
        && link.network().is_some_and(|n| n.dhcp_server)
}

fn disable_dhcp_server(network: &mut Network, reason: &str) -> Result {
    log_warning!(
        "{}: DHCPServer= is enabled{reason}. Disabling DHCP server.",
        network.filename
    );
    network.dhcp_server = false;
    Ok(())
}

/// `addresses` are those of the network without duplicates, to which the server's is added.
pub fn network_adjust_dhcp_server(
    m: &mut Manager,
    network: &mut Network,
    addresses: &mut IndexSet<Rc<Address>>,
) -> Result {
    if !network.dhcp_server {
        return Ok(());
    }
    if network.bond.is_some() {
        return disable_dhcp_server(network, " for bond slave");
    }

    if as_ipv4(network.dhcp_relay_target_address).is_some() {
        // These settings are replaced by ServerAddress= and RemoteId= in the section [DHCPRelay] of networkd.conf.
        if as_ipv4(m.dhcp_relay_server_address).is_none() {
            m.dhcp_relay_server_address = network.dhcp_relay_target_address;
            if m.dhcp_relay_remote_id.is_empty() {
                m.dhcp_relay_remote_id = std::mem::take(&mut network.dhcp_relay_remote_id);
            }
        }
        if as_ipv4(network.dhcp_relay_agent_address_in_addr).is_none() {
            network.dhcp_relay_agent_address_in_addr =
                as_ipv4(Some(network.dhcp_server_address_in_addr.into())).map(IpAddr::V4);
        }
        network.dhcp_relay_interface_mode = Some(DhcpRelayInterfaceMode::Compat);
        network.dhcp_server = false;
        return Ok(());
    }

    if network.dhcp_server_address_prefixlen == 0 {
        // The address is not specified, hence find a static one that is suitable.
        let suitable = |a: &&Rc<Address>| {
            a.family == AF_INET
                && !in_addr_is_localhost(a.in_addr)
                && !in_addr_is_link_local(a.in_addr)
                && a.in_addr_peer.get().is_none()
        };
        let Some(address) = network.addresses_by_section.values().find(suitable) else {
            return disable_dhcp_server(network, ", but no suitable static address configured");
        };
        address.used_by_dhcp_server.set(true);
        network.dhcp_server_address = Some(Rc::clone(address));
        return Ok(());
    }

    // It is specified. If there is no [Address] section for it, then add one.
    let (in_addr, prefixlen) = (
        network.dhcp_server_address_in_addr,
        network.dhcp_server_address_prefixlen,
    );
    if let Some(existing) = addresses.get(&Address::new(in_addr.into(), prefixlen)) {
        network.dhcp_server_address = Some(Rc::clone(existing));
        return Ok(());
    }

    let line =
        by_section_find_unused_line(network.addresses_by_section.keys(), Some(&network.filename))
            .map_err(|e| {
            log_warning_errno!(
                e,
                "{}: Failed to find unused line number for DHCP server address",
                network.filename
            )
        })?;
    let section = ConfigSection::new(&network.filename, line);
    let mut a = Address {
        family: AF_INET,
        in_addr: in_addr.into(),
        prefixlen: Cell::new(prefixlen),
        requested_as_null: Cell::new(in_addr.is_unspecified()),
        used_by_dhcp_server: Cell::new(true),
        ..Address::new_static(section.clone())
    };
    address_section_verify(&mut a)?;

    let a = Rc::new(a);
    network.addresses_by_section.insert(section, Rc::clone(&a));
    addresses.insert(Rc::clone(&a));
    network.dhcp_server_address = Some(a);
    Ok(())
}

fn link_get_dhcp_server_persist_leases(m: &Manager, link: &Link) -> DhcpServerPersistLeases {
    link.network()
        .and_then(|n| n.dhcp_server_persist_leases)
        .unwrap_or(m.dhcp_server_persist_leases)
}

/// The path is relative to the descriptor, if there is one. `None` if leases are not saved, `EBUSY` if the storage is not ready.
fn link_get_dhcp_server_lease_file<'a>(
    m: &'a Manager,
    link: &Link,
) -> Result<Option<(Option<BorrowedFd<'a>>, String)>> {
    let ifname = link.ifname();
    Ok(match link_get_dhcp_server_persist_leases(m, link) {
        DhcpServerPersistLeases::No => None,
        DhcpServerPersistLeases::Yes => {
            let dir_fd = m.persistent_storage_fd.as_ref().ok_or(Errno::EBUSY)?;
            Some((Some(dir_fd.as_fd()), format!("dhcp-server-lease/{ifname}")))
        }
        DhcpServerPersistLeases::Runtime => Some((
            None,
            format!("/run/systemd/netif/dhcp-server-lease/{ifname}"),
        )),
    })
}

/// If the address of the server is configured as a null address, that of the previous instance is used again. `ENOENT` if there
/// is none, or this is not the address of the server.
pub fn address_acquire_from_dhcp_server_leases_file(
    m: &Manager,
    link: &Rc<Link>,
    address: &Address,
) -> Result<Ipv4Addr> {
    if address.family != AF_INET
        || !address.used_by_dhcp_server.get()
        || !link_dhcp4_server_enabled(link)
    {
        return Err(Errno::ENOENT);
    }

    let (dir_fd, lease_file) = link_get_dhcp_server_lease_file(m, link)?.ok_or(Errno::ENOENT)?;
    match dhcp_server_leases_file_get_server_address(dir_fd, &lease_file) {
        Ok((a, prefixlen)) if prefixlen == address.prefixlen.get() => Ok(a),
        Ok(_) | Err(Errno::ENOENT) => Err(Errno::ENOENT),
        Err(e) => {
            let reason = match e {
                Errno::ENXIO => "expected JSON content not found".into(),
                Errno::EINVAL => "invalid JSON".into(),
                e => strerror(e),
            };
            log_warning_errno_field!(e, "Failed to load lease file {lease_file}: {reason}");
            Err(e)
        }
    }
}

/// Does nothing if it is not configured yet.
pub fn link_start_dhcp4_server(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(server) = link.dhcp_server.borrow().clone() else {
        return Ok(());
    };
    if !link_has_carrier(link) || server.is_running() {
        return Ok(());
    }

    match link_get_dhcp_server_lease_file(m, link) {
        Ok(Some((dir_fd, lease_file))) => server.set_lease_file(dir_fd, Some(&lease_file))?,
        Ok(None) => {}
        Err(Errno::EBUSY) => return Ok(()),
        Err(e) => return Err(e),
    }

    server.start(m)?;
    log_link_debug!(link, "Offering DHCPv4 leases");
    Ok(())
}

pub fn manager_toggle_dhcp4_server_state(m: &mut Manager, start: bool) {
    for link in m.links() {
        let Some(server) = link.dhcp_server.borrow().clone() else {
            continue;
        };
        if link_get_dhcp_server_persist_leases(m, &link) != DhcpServerPersistLeases::Yes {
            continue;
        }

        // The lease file cannot be set while the server is running, hence stop it even if it is to be started.
        server.stop(m);
        if start && let Err(e) = link_start_dhcp4_server(m, &link) {
            log_link_debug_errno!(link, e, "Failed to start DHCP server, ignoring");
        }
    }
}

/// `None` if none is wanted, or none was found automatically.
fn dhcp_server_find_uplink(m: &Manager, link: &Rc<Link>) -> Result<Option<Rc<Link>>> {
    let network = link.network().ok_or(Errno::EINVAL)?;
    if let Some(name) = &network.dhcp_server_uplink_name {
        return link_get_by_name(m, name).map(Some);
    }
    match network.dhcp_server_uplink_index {
        UPLINK_INDEX_AUTO => Ok(manager_find_uplink(m, AF_INET, Some(link)).ok()),
        index if index > 0 => link_get_by_index(m, index).map(Some),
        _ => Ok(None),
    }
}

fn link_push_uplink_to_dhcp_server(
    link: &Link,
    what: DhcpLeaseServerType,
    s: &DhcpServer,
) -> Result {
    let Some(network) = link.network() else {
        return Ok(());
    };

    log_link_debug!(
        link,
        "Copying {} from link",
        dhcp_lease_server_type_to_string(what)
    );

    // For DNS and NTP there are servers that are configured locally, along with those from the lease. Names of NTP servers cannot
    // be propagated.
    let usable = |a: IpAddr| as_ipv4(Some(a)).filter(|a| in4_addr_is_non_local(*a));
    let (mut addresses, use_dhcp_lease_data): (Vec<Ipv4Addr>, bool) = match what {
        DhcpLeaseServerType::Dns => (
            network
                .dns_settings
                .dns
                .iter()
                .filter_map(|d| usable(d.address))
                .collect(),
            link_get_use_dns(link, NetworkConfigSource::Dhcp4),
        ),
        DhcpLeaseServerType::Ntp => (
            network
                .ntp
                .iter()
                .filter_map(|n| usable(in_addr_from_string(AF_INET, n).ok()?))
                .collect(),
            link_get_use_ntp(link, NetworkConfigSource::Dhcp4),
        ),
        DhcpLeaseServerType::Sip => (Vec::new(), network.dhcp_use_sip),
        DhcpLeaseServerType::Pop3 | DhcpLeaseServerType::Smtp | DhcpLeaseServerType::Lpr => {
            (Vec::new(), true)
        }
    };

    if use_dhcp_lease_data
        && let Some(lease) = &*link.dhcp_lease.borrow()
        && let Ok(servers) = lease.get_servers(what)
    {
        addresses.extend(servers.iter().filter(|a| in4_addr_is_non_local(**a)));
    }

    if addresses.is_empty() {
        return Ok(());
    }
    s.set_servers(what, &addresses).map(drop)
}

fn dhcp4_server_parse_dns_server_string_and_warn(
    string: &str,
    addresses: &mut Vec<Ipv4Addr>,
) -> Result {
    let mut p = Some(string);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        match in_addr_ifindex_name_from_string_auto(&word) {
            Ok(a) => {
                addresses.extend(as_ipv4(Some(a.address)).filter(|a| in4_addr_is_non_local(*a)))
            }
            Err(e) => {
                log_warning_errno!(e, "Failed to parse DNS server address '{word}', ignoring");
            }
        }
    }
    Ok(())
}

fn dhcp4_server_set_dns_from_resolve_conf(server: &DhcpServer) -> Result {
    let mut f = match File::open(PRIVATE_UPLINK_RESOLV_CONF).map_err(|e| errno_of(&e)) {
        Ok(f) => BufReader::new(f),
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Failed to open {PRIVATE_UPLINK_RESOLV_CONF}"
            ));
        }
    };

    let mut addresses = Vec::new();
    while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read {PRIVATE_UPLINK_RESOLV_CONF}"))?
    {
        if line.starts_with(['#', ';']) {
            continue;
        }
        let Some(a) = first_word(&line, "nameserver") else {
            continue;
        };
        if let Err(e) = dhcp4_server_parse_dns_server_string_and_warn(a, &mut addresses) {
            log_warning_errno_field!(e, "Failed to parse DNS server address '{a}', ignoring.");
        }
    }

    if addresses.is_empty() {
        return Ok(());
    }
    server
        .set_servers(DhcpLeaseServerType::Dns, &addresses)
        .map(drop)
}

/// `ENXIO` if no domain is configured, and the hostname does not have one.
fn dhcp_server_set_domain(network: &Network, server: &DhcpServer) -> Result {
    if !network.dhcp_server_emit_domain {
        return Ok(());
    }
    if let Some(domain) = &network.dhcp_server_domain {
        return server.set_domain_name(Some(domain)).map(drop);
    }

    let hostname =
        gethostname_full(GetHostnameFlags::ALLOW_LOCALHOST | GetHostnameFlags::FALLBACK_DEFAULT)?;
    let mut domain = hostname.as_str();
    dns_label_unescape(&mut domain, DnsLabelFlags::empty())?;
    if domain.is_empty() {
        return Err(Errno::ENXIO);
    }
    server.set_domain_name(Some(domain)).map(drop)
}

#[expect(
    clippy::too_many_lines,
    reason = "applies setting after setting in the order of upstream"
)]
fn dhcp4_server_configure(m: &mut Manager, link: &Rc<Link>) -> Result {
    log_link_debug!(link, "Configuring DHCP Server.");

    if link.dhcp_server.borrow().is_some() {
        return Err(Errno::EBUSY);
    }
    let network = link.network().ok_or(Errno::EINVAL)?;

    let server = DhcpServer::new(link.ifindex)?;
    *link.dhcp_server.borrow_mut() = Some(Rc::clone(&server));
    server.attach_event(0)?;

    let weak = Rc::downgrade(link);
    server.set_callback(Some(Rc::new(move |m: &mut Manager, _: &_, _| {
        if let Some(link) = weak.upgrade() {
            dhcp_server_callback(m, &link);
        }
    })));

    let address = network
        .dhcp_server_address
        .as_ref()
        .and_then(|a| address_get(link, a))
        .and_then(|a| Some((as_ipv4(Some(a.in_addr))?, a.prefixlen.get())))
        .ok_or(Errno::ENOENT)
        .map_err(|e| {
            log_link_error_errno!(
                link,
                e,
                "Failed to find suitable address for DHCPv4 server instance"
            )
        })?;
    // The subnet of the address of the server is the pool.
    server
        .configure_pool(
            address.0,
            address.1,
            network.dhcp_server_pool_offset,
            network.dhcp_server_pool_size,
        )
        .map_err(|e| {
            log_link_error_errno!(
                link,
                e,
                "Failed to configure address pool for DHCPv4 server instance"
            )
        })?;

    if network.dhcp_server_max_lease_time_usec > 0 {
        server.set_max_lease_time(network.dhcp_server_max_lease_time_usec);
    }
    if network.dhcp_server_default_lease_time_usec > 0 {
        server.set_default_lease_time(network.dhcp_server_default_lease_time_usec);
    }
    server
        .set_ipv6_only_preferred_usec(network.dhcp_server_ipv6_only_preferred_usec)
        .map_err(|e| {
            log_link_error_errno!(
                link,
                e,
                "Failed to set IPv6 only preferred time for DHCPv4 server instance"
            )
        })?;

    server.set_boot_server_address(
        as_ipv4(network.dhcp_server_boot_server_address).unwrap_or(Ipv4Addr::UNSPECIFIED),
    );
    server
        .set_boot_server_name(network.dhcp_server_boot_server_name.as_deref())
        .map_err(|e| {
            log_link_warning_errno!(
                link,
                e,
                "Failed to set boot server name for DHCPv4 server instance"
            )
        })?;
    server
        .set_boot_filename(network.dhcp_server_boot_filename.as_deref())
        .map_err(|e| {
            log_link_warning_errno!(
                link,
                e,
                "Failed to set boot filename for DHCPv4 server instance"
            )
        })?;
    server.set_rapid_commit(network.dhcp_server_rapid_commit);

    let mut acquired_uplink = None;
    for (what, emit) in DhcpLeaseServerType::ALL
        .into_iter()
        .zip(&network.dhcp_server_emit)
    {
        if !emit.emit {
            continue;
        }
        let r = if !emit.addresses.is_empty() {
            server.set_servers(what, &emit.addresses).map(drop)
        } else {
            // Nothing is configured explicitly, hence take what the uplink has.
            let uplink = acquired_uplink
                .get_or_insert_with(|| dhcp_server_find_uplink(m, link).ok().flatten());
            match uplink {
                Some(uplink) if uplink.network().is_some() => {
                    link_push_uplink_to_dhcp_server(uplink, what, &server)
                }
                _ if what == DhcpLeaseServerType::Dns => {
                    dhcp4_server_set_dns_from_resolve_conf(&server)
                }
                _ => {
                    log_link_debug!(
                        link,
                        "Not emitting {} on link, couldn't find suitable uplink.",
                        dhcp_lease_server_type_to_string(what)
                    );
                    continue;
                }
            }
        };
        if let Err(e) = r {
            let what = dhcp_lease_server_type_to_string(what);
            log_link_warning_errno!(link, e, "Failed to set {what} for DHCP server, ignoring");
        }
    }

    if network.dhcp_server_emit_router {
        server.set_router(Some(
            as_ipv4(network.dhcp_server_router).unwrap_or(Ipv4Addr::UNSPECIFIED),
        ));
    }

    if network.dhcp_server_emit_timezone {
        let tz = network
            .dhcp_server_timezone
            .clone()
            .map_or_else(get_timezone, Ok);
        match tz {
            Ok(tz) => {
                server.set_timezone(&tz).map_err(|e| {
                    log_link_error_errno!(link, e, "Failed to set timezone for DHCP server")
                })?;
            }
            Err(e) => {
                log_link_warning_errno!(
                    link,
                    e,
                    "Failed to determine timezone, not sending timezone"
                );
            }
        }
    }

    match dhcp_server_set_domain(&network, &server) {
        Ok(()) => {}
        Err(Errno::ENXIO) => {
            log_link_warning_errno_field!(
                link,
                Errno::ENXIO,
                "Cannot get domain from the current hostname, DHCP server will not emit domain option."
            );
        }
        Err(e) => {
            return Err(log_link_error_errno!(
                link,
                e,
                "Failed to set domain name for DHCP server"
            ));
        }
    }

    server.set_extra_options(Some(network.dhcp_server_extra_options.clone()));
    server.set_vendor_options(Some(network.dhcp_server_vendor_options.clone()));

    for l in network.dhcp_static_leases_by_section.values() {
        server
            .set_static_lease(Some(l.address), &l.client_id, l.hostname.as_deref())
            .map_err(|e| {
                log_link_error_errno!(link, e, "Failed to set DHCPv4 static lease for DHCP server")
            })?;
    }

    link_start_dhcp4_server(m, link)
        .map_err(|e| log_link_error_errno!(link, e, "Could not start DHCPv4 server instance"))?;

    let _ = manager_notify_hook_filters(m);
    Ok(())
}

fn dhcp_server_is_ready_to_configure(m: &Manager, link: &Rc<Link>) -> bool {
    link_is_ready_to_configure(m, link, false)
        && link_has_carrier(link)
        && link.static_addresses_configured.get()
        && link
            .network()
            .and_then(|n| address_get(link, n.dhcp_server_address.as_ref()?))
            .is_some_and(|a| address_is_ready(link, &a))
        && dhcp_server_find_uplink(m, link)
            .is_ok_and(|uplink| uplink.is_none_or(|u| u.network().is_some()))
}

fn dhcp_server_process_request(m: &mut Manager, _: &Rc<Request>, link: &Rc<Link>) -> Result<bool> {
    if !dhcp_server_is_ready_to_configure(m, link) {
        return Ok(false);
    }
    dhcp4_server_configure(m, link)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure DHCP server"))?;
    Ok(true)
}

pub fn link_request_dhcp_server(m: &mut Manager, link: &Rc<Link>) -> Result {
    if !link_dhcp4_server_enabled(link) || link.dhcp_server.borrow().is_some() {
        return Ok(());
    }

    log_link_debug!(link, "Requesting DHCP server.");
    link_queue_request(
        m,
        link,
        RequestType::DhcpServer,
        dhcp_server_process_request,
    )
    .map(drop)
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to request configuration of DHCP server"))
}

fn config_parse_dhcp_server_emit(
    c: &ParseContext<'_>,
    emit: &mut NetworkDhcpServerEmitAddress,
) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    if rvalue.is_empty() {
        emit.addresses.clear();
        return Ok(true);
    }

    let mut p = Some(rvalue);
    loop {
        let w = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(w)) => w,
            Ok(None) => return Ok(true),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to extract word, ignoring: {rvalue}"
                );
                return Ok(false);
            }
        };
        if w == "_server_address" {
            // The server replaces a null address by its own.
            emit.addresses.push(Ipv4Addr::UNSPECIFIED);
            continue;
        }
        match in_addr_from_string(AF_INET, &w) {
            Ok(a) => match as_ipv4(Some(a)) {
                Some(a) => emit.addresses.push(a),
                None => conf_log!(
                    c,
                    LOG_WARNING,
                    "Found a null address in {lvalue}=, ignoring."
                ),
            },
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {lvalue}= address '{w}', ignoring"
                );
            }
        }
    }
}

fn config_parse_dhcp_server_address(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    if rvalue.is_empty() {
        network.dhcp_server_address_in_addr = Ipv4Addr::UNSPECIFIED;
        network.dhcp_server_address_prefixlen = 0;
        return Ok(true);
    }
    let r = in_addr_prefix_from_string(rvalue, AF_INET).map(|p| (p.address, p.prefixlen));
    let Ok((IpAddr::V4(a), prefixlen)) = r else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            r,
            "Failed to parse {lvalue}=, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    };
    if in_addr_is_localhost(a.into()) || in_addr_is_link_local(a.into()) {
        conf_log!(
            c,
            LOG_WARNING,
            "DHCP server address cannot be a localhost or link-local address, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    }
    network.dhcp_server_address_in_addr = a;
    network.dhcp_server_address_prefixlen = prefixlen;
    Ok(true)
}

fn config_parse_dhcp_server_ipv6_only_preferred(
    c: &ParseContext<'_>,
    usec: &mut Usec,
) -> Result<bool> {
    let (section, lvalue, rvalue) = (c.section.unwrap_or_default(), c.lvalue, c.rvalue);
    if rvalue.is_empty() {
        *usec = 0;
        return Ok(true);
    }
    let t = match parse_sec(rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse [{section}] {lvalue}=, ignoring assignment: {rvalue}"
            );
            return Ok(false);
        }
    };
    if t < MIN_V6ONLY_WAIT_USEC && !network_test_mode_enabled() {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid [{section}] {lvalue}=, ignoring assignment: {rvalue}"
        );
        return Ok(false);
    }
    *usec = t;
    Ok(true)
}

/// For .network files, where it can be left out, and for networkd.conf.
pub fn config_parse_dhcp_server_persist_leases<T: From<DhcpServerPersistLeases>>(
    c: &ParseContext<'_>,
    data: &mut T,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        DhcpServerPersistLeases::from_string_with_boolean(s, DhcpServerPersistLeases::Yes)
            .map(T::from)
    })
}

macro_rules! emit {
    ($network:ident, $what:ident) => {
        $network.dhcp_server_emit[DhcpLeaseServerType::$what as usize]
    };
}

config_items! {
    pub fn network_items(n: &mut Network) {
        "DHCPServer.ServerAddress": config_parse_dhcp_server_address;
        "DHCPServer.UplinkInterface": config_parse_uplink;
        "DHCPServer.RelayTarget": config_parse_in_addr_non_null, AF_INET => n.dhcp_relay_target_address;
        "DHCPServer.RelayAgentCircuitId": config_parse_dhcp_option, 1 => n.dhcp_relay_circuit_id;
        "DHCPServer.RelayAgentRemoteId": config_parse_dhcp_option, 1 => n.dhcp_relay_remote_id;
        "DHCPServer.MaxLeaseTimeSec": config_parse_sec => n.dhcp_server_max_lease_time_usec;
        "DHCPServer.DefaultLeaseTimeSec": config_parse_sec => n.dhcp_server_default_lease_time_usec;
        "DHCPServer.IPv6OnlyPreferredSec": config_parse_dhcp_server_ipv6_only_preferred => n.dhcp_server_ipv6_only_preferred_usec;
        "DHCPServer.EmitDNS": config_parse_bool => emit!(n, Dns).emit;
        "DHCPServer.DNS": config_parse_dhcp_server_emit => emit!(n, Dns);
        "DHCPServer.EmitNTP": config_parse_bool => emit!(n, Ntp).emit;
        "DHCPServer.NTP": config_parse_dhcp_server_emit => emit!(n, Ntp);
        "DHCPServer.EmitSIP": config_parse_bool => emit!(n, Sip).emit;
        "DHCPServer.SIP": config_parse_dhcp_server_emit => emit!(n, Sip);
        "DHCPServer.EmitPOP3": config_parse_bool => emit!(n, Pop3).emit;
        "DHCPServer.POP3": config_parse_dhcp_server_emit => emit!(n, Pop3);
        "DHCPServer.EmitSMTP": config_parse_bool => emit!(n, Smtp).emit;
        "DHCPServer.SMTP": config_parse_dhcp_server_emit => emit!(n, Smtp);
        "DHCPServer.EmitLPR": config_parse_bool => emit!(n, Lpr).emit;
        "DHCPServer.LPR": config_parse_dhcp_server_emit => emit!(n, Lpr);
        "DHCPServer.EmitRouter": config_parse_bool => n.dhcp_server_emit_router;
        "DHCPServer.Router": config_parse_in_addr_non_null, AF_INET => n.dhcp_server_router;
        "DHCPServer.EmitTimezone": config_parse_bool => n.dhcp_server_emit_timezone;
        "DHCPServer.Timezone": config_parse_timezone => n.dhcp_server_timezone;
        "DHCPServer.EmitDomain": config_parse_bool => n.dhcp_server_emit_domain;
        "DHCPServer.Domain": config_parse_dns_name => n.dhcp_server_domain;
        "DHCPServer.PoolOffset": config_parse_uint32 => n.dhcp_server_pool_offset;
        "DHCPServer.PoolSize": config_parse_uint32 => n.dhcp_server_pool_size;
        "DHCPServer.SendOption": config_parse_dhcp_option_tlv => n.dhcp_server_extra_options;
        "DHCPServer.SendVendorOption": config_parse_dhcp_option_tlv => n.dhcp_server_vendor_options;
        "DHCPServer.BindToInterface": config_parse_warn_compat, Disabled::Legacy as i32;
        "DHCPServer.BootServerAddress": config_parse_in_addr_non_null, AF_INET => n.dhcp_server_boot_server_address;
        "DHCPServer.BootServerName": config_parse_dns_name => n.dhcp_server_boot_server_name;
        "DHCPServer.BootFilename": config_parse_string, ConfigParseStringFlags::SAFE_AND_ASCII.bits() => n.dhcp_server_boot_filename;
        "DHCPServer.RapidCommit": config_parse_bool => n.dhcp_server_rapid_commit;
        "DHCPServer.PersistLeases": config_parse_dhcp_server_persist_leases => n.dhcp_server_persist_leases;
        "DHCPServer.LocalLeaseDomain": config_parse_dns_name => n.dhcp_server_local_lease_domain;
    }
}

#[cfg(test)]
#[path = "tests/networkd_dhcp_server.rs"]
pub(crate) mod tests;
