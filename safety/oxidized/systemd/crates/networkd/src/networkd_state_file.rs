//! The files in /run/systemd/netif/, in which others find the states of links and of the network as a whole.

use std::hash::Hash;
use std::io::Write;
use std::os::fd::AsRawFd;

use libsystemd_network::network_internal::{
    serialize_dnr, serialize_in_addrs, serialize_in6_addrs,
};
use libsystemd_network::network_util::link_required_address_family_to_string;
use libsystemd_network::sd_dhcp_lease::DhcpLeaseServerType;
use libsystemd_network::sd_dns_resolver::{dns_resolvers_to_dot_addrs, dns_resolvers_to_dot_strv};
use sd_basic::escape::xescape;
use sd_basic::fs_util::conservative_rename;
use sd_basic::in_addr_util::{in_addr_to_string, in4_addr_is_non_local};
use sd_basic::socket_netlink::InAddrFull;
use sd_basic::string_util::yes_no;
use sd_basic::tmpfile_util::fopen_temporary;
use sd_netlink::linux::IFF_LOOPBACK;

use crate::forward::*;
use crate::networkd_dhcp_common::link_get_captive_portal;
use crate::networkd_dhcp6::link_serialize_dhcp6_client;
use crate::networkd_dns::{
    DnsName, DnsNameSet, UseDomains, link_get_use_dnr, link_get_use_dns, link_get_use_domains,
};
use crate::networkd_link::{link_required_family_for_online, link_required_operstate_for_online};
use crate::networkd_manager_bus::manager_send_changed;
use crate::networkd_ntp::link_get_use_ntp;
use crate::networkd_wwan::link_get_bearer;
use crate::prelude::*;

fn put_dns_servers(s: &mut IndexSet<String>, ifindex: i32, dns: &[InAddrFull]) {
    for a in dns {
        if a.ifindex != 0 && a.ifindex != ifindex {
            return;
        }
        s.insert(a.to_string());
    }
}

fn put_in4_addrv(s: &mut IndexSet<String>, addresses: &[Ipv4Addr]) {
    s.extend(
        addresses
            .iter()
            .filter(|a| in4_addr_is_non_local(**a))
            .map(|a| in_addr_to_string((*a).into())),
    );
}

fn put_all<T, I: IntoIterator>(s: &mut IndexSet<T>, items: Result<I>)
where
    T: Hash + Eq + From<I::Item>,
{
    if let Ok(items) = items {
        s.extend(items.into_iter().map(T::from));
    }
}

fn to_strings(addresses: Result<&[Ipv6Addr]>) -> Result<impl Iterator<Item = String>> {
    addresses.map(|a| a.iter().map(|a| in_addr_to_string((*a).into())))
}

fn names(domains: Result<&[String]>) -> Result<impl Iterator<Item = DnsName>> {
    domains.map(|d| d.iter().map(|d| DnsName(d.clone())))
}

fn link_put_dns(m: &Manager, link: &Rc<Link>, network: &Network, s: &mut IndexSet<String>) {
    if let Some(dns) = &link.dns_settings.borrow().dns {
        return put_dns_servers(s, link.ifindex, dns);
    }
    put_dns_servers(s, link.ifindex, &network.dns_settings.dns);
    if let Some(b) = link_get_bearer(m, link) {
        put_dns_servers(s, link.ifindex, &b.dns.borrow());
    }

    if let Some(lease) = &*link.dhcp_lease.borrow() {
        if link_get_use_dns(link, NetworkConfigSource::Dhcp4) {
            put_in4_addrv(s, lease.get_dns().unwrap_or_default());
        }
        if link_get_use_dnr(link, NetworkConfigSource::Dhcp4) {
            put_dns_servers(
                s,
                link.ifindex,
                &dns_resolvers_to_dot_addrs(lease.get_dnr().unwrap_or_default()),
            );
        }
    }
    if let Some(lease) = &*link.dhcp6_lease.borrow() {
        if link_get_use_dns(link, NetworkConfigSource::Dhcp6) {
            put_all(s, to_strings(lease.get_dns()));
        }
        if link_get_use_dnr(link, NetworkConfigSource::Dhcp6) {
            put_dns_servers(
                s,
                link.ifindex,
                &dns_resolvers_to_dot_addrs(lease.get_dnr().unwrap_or_default()),
            );
        }
    }
    if link_get_use_dns(link, NetworkConfigSource::NDisc) {
        s.extend(
            link.ndisc_rdnss
                .borrow()
                .iter()
                .map(|a| in_addr_to_string(a.data.into())),
        );
    }
    if link_get_use_dnr(link, NetworkConfigSource::NDisc) {
        for a in &*link.ndisc_dnr.borrow() {
            put_dns_servers(
                s,
                link.ifindex,
                &dns_resolvers_to_dot_addrs(std::slice::from_ref(&a.data)),
            );
        }
    }
}

fn link_put_ntp(link: &Link, network: &Network, s: &mut IndexSet<String>) {
    if let Some(ntp) = &*link.ntp.borrow() {
        s.extend(ntp.iter().cloned());
        return;
    }
    s.extend(network.ntp.iter().cloned());

    if let Some(lease) = &*link.dhcp_lease.borrow()
        && link_get_use_ntp(link, NetworkConfigSource::Dhcp4)
    {
        put_in4_addrv(s, lease.get_ntp().unwrap_or_default());
    }
    if let Some(lease) = &*link.dhcp6_lease.borrow()
        && link_get_use_ntp(link, NetworkConfigSource::Dhcp6)
    {
        put_all(s, to_strings(lease.get_ntp_addrs()));
        put_all(s, lease.get_ntp_fqdn());
    }
}

fn link_put_sip(link: &Link, network: &Network, s: &mut IndexSet<DnsName>) {
    if let Some(lease) = &*link.dhcp_lease.borrow()
        && network.dhcp_use_sip
    {
        let mut addresses = IndexSet::new();
        put_in4_addrv(&mut addresses, lease.get_sip().unwrap_or_default());
        s.extend(addresses.into_iter().map(DnsName));
    }
    if let Some(lease) = &*link.dhcp6_lease.borrow()
        && network.dhcp6_use_sip
    {
        s.extend(
            to_strings(lease.get_sip_addrs())
                .into_iter()
                .flatten()
                .map(DnsName),
        );
        s.extend(names(lease.get_sip_domains()).into_iter().flatten());
    }
}

/// The domains that come from leases and routers and are used in this way.
fn link_dynamic_domains(m: &Manager, link: &Link, use_domains: UseDomains) -> Vec<String> {
    let mut domains = Vec::new();
    if let Some(lease) = &*link.dhcp_lease.borrow()
        && link_get_use_domains(m, link, NetworkConfigSource::Dhcp4) == use_domains
    {
        domains.extend(lease.get_domainname().ok().map(str::to_owned));
        domains.extend(lease.get_search_domains().into_iter().flatten().cloned());
    }
    if let Some(lease) = &*link.dhcp6_lease.borrow()
        && link_get_use_domains(m, link, NetworkConfigSource::Dhcp6) == use_domains
    {
        domains.extend(lease.get_domains().into_iter().flatten().cloned());
    }
    if link_get_use_domains(m, link, NetworkConfigSource::NDisc) == use_domains {
        domains.extend(link.ndisc_dnssl.borrow().iter().map(|d| d.data.clone()));
    }
    domains
}

/// The domains in question of the link, or else of the network with those that are dynamic.
fn link_domains(m: &Manager, link: &Link, network: &Network, is_route: bool) -> Vec<String> {
    let settings = link.dns_settings.borrow();
    let (of_link, of_network, use_domains) = if is_route {
        (
            &settings.route_domains,
            &network.dns_settings.route_domains,
            UseDomains::Route,
        )
    } else {
        (
            &settings.search_domains,
            &network.dns_settings.search_domains,
            UseDomains::Yes,
        )
    };
    let list = |set: &DnsNameSet| set.iter().map(|d| d.0.clone()).collect::<Vec<_>>();
    match of_link {
        Some(domains) => list(domains),
        None => [list(of_network), link_dynamic_domains(m, link, use_domains)].concat(),
    }
}

/// Replaces the file, so that whoever reads it sees all or nothing of the change.
fn write_state_file(path: &str, content: &str) -> Result {
    let (mut f, temp_path) = fopen_temporary(path)?;
    // SAFETY: a valid descriptor.
    unsafe { libc::fchmod(f.as_raw_fd(), 0o644) };
    let r = f
        .write_all(content.as_bytes())
        .map_err(|e| e.raw_os_error().map_or(Errno::EIO, Errno::from_raw))
        .and_then(|()| conservative_rename(&temp_path, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    r.map(drop)
}

/// `ordered_set_print()`
fn print_set<T>(f: &mut String, field: &str, items: impl IntoIterator<Item = T>)
where
    T: AsRef<str>,
{
    let items: Vec<T> = items.into_iter().collect();
    if !items.is_empty() {
        let joined: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
        *f += &format!("{field}{}\n", joined.join(" "));
    }
}

pub fn manager_save(m: &mut Manager) -> Result {
    if m.state_file.is_empty() {
        return Ok(());
    }
    let mut operstate = LinkOperationalState::Off;
    let mut carrier_state = LinkCarrierState::Off;
    let mut address_state = LinkAddressState::Off;
    let mut ipv4_address_state = LinkAddressState::Off;
    let mut ipv6_address_state = LinkAddressState::Off;
    let (mut offline, mut online) = (false, false);
    let (mut dns, mut ntp, mut sip) = (IndexSet::new(), IndexSet::new(), IndexSet::new());
    let (mut search_domains, mut route_domains) = (DnsNameSet::new(), DnsNameSet::new());

    for link in m.links() {
        if link.flags.get() & IFF_LOOPBACK != 0 {
            continue;
        }
        operstate = operstate.max(link.operstate.get());
        carrier_state = link
            .carrier_state
            .get()
            .map_or(carrier_state, |s| s.max(carrier_state));
        address_state = address_state.max(link.address_state.get());
        ipv4_address_state = ipv4_address_state.max(link.ipv4_address_state.get());
        ipv6_address_state = ipv6_address_state.max(link.ipv6_address_state.get());

        let Some(network) = link.network() else {
            continue;
        };
        if network.required_for_online != Some(false) {
            offline |= link.online_state.get() == Some(LinkOnlineState::Offline);
            online |= link.online_state.get() == Some(LinkOnlineState::Online);
        }
        link_put_dns(m, &link, &network, &mut dns);
        link_put_ntp(&link, &network, &mut ntp);
        link_put_sip(&link, &network, &mut sip);
        search_domains.extend(
            link_domains(m, &link, &network, false)
                .into_iter()
                .map(DnsName),
        );
        route_domains.extend(
            link_domains(m, &link, &network, true)
                .into_iter()
                .map(DnsName),
        );
    }
    if carrier_state >= LinkCarrierState::Enslaved {
        carrier_state = LinkCarrierState::Carrier;
    }
    let online_state = match (online, offline) {
        (true, true) => Some(LinkOnlineState::Partial),
        (true, false) => Some(LinkOnlineState::Online),
        (false, true) => Some(LinkOnlineState::Offline),
        (false, false) => None,
    };

    let mut f = format!(
        "# This is private data. Do not parse.\n\
         OPER_STATE={operstate}\n\
         CARRIER_STATE={carrier_state}\n\
         ADDRESS_STATE={address_state}\n\
         IPV4_ADDRESS_STATE={ipv4_address_state}\n\
         IPV6_ADDRESS_STATE={ipv6_address_state}\n"
    );
    if let Some(s) = online_state {
        f += &format!("ONLINE_STATE={s}\n");
    }
    print_set(&mut f, "DNS=", dns);
    print_set(&mut f, "NTP=", ntp);
    print_set(&mut f, "SIP=", sip.iter().map(|d| &d.0));
    print_set(&mut f, "DOMAINS=", search_domains.iter().map(|d| &d.0));
    print_set(&mut f, "ROUTE_DOMAINS=", route_domains.iter().map(|d| &d.0));
    write_state_file(&m.state_file, &f)?;

    fn update<T: PartialEq>(
        old: &mut T,
        new: T,
        name: &'static str,
        changed: &mut Vec<&'static str>,
    ) {
        if *old != new {
            *old = new;
            changed.push(name);
        }
    }
    let mut changed = Vec::new();
    update(
        &mut m.operational_state,
        operstate,
        "OperationalState",
        &mut changed,
    );
    update(
        &mut m.carrier_state,
        Some(carrier_state),
        "CarrierState",
        &mut changed,
    );
    update(
        &mut m.address_state,
        address_state,
        "AddressState",
        &mut changed,
    );
    update(
        &mut m.ipv4_address_state,
        ipv4_address_state,
        "IPv4AddressState",
        &mut changed,
    );
    update(
        &mut m.ipv6_address_state,
        ipv6_address_state,
        "IPv6AddressState",
        &mut changed,
    );
    update(
        &mut m.online_state,
        online_state,
        "OnlineState",
        &mut changed,
    );
    if !changed.is_empty()
        && let Err(e) = manager_send_changed(m, &changed)
    {
        log_warning_errno!(e, "Could not emit changed properties, ignoring");
    }
    m.dirty = false;
    Ok(())
}

/// A line of values with spaces in between.
struct Line<'a> {
    f: &'a mut String,
    space: bool,
}

impl<'a> Line<'a> {
    fn new(f: &'a mut String, field: &str) -> Self {
        *f += field;
        Self { f, space: false }
    }

    fn add(&mut self, s: impl AsRef<str>) {
        if std::mem::replace(&mut self.space, true) {
            self.f.push(' ');
        }
        *self.f += s.as_ref();
    }

    fn add_all<T: AsRef<str>>(&mut self, items: impl IntoIterator<Item = T>) {
        items.into_iter().for_each(|s| self.add(s));
    }

    fn end(self) {
        self.f.push('\n');
    }
}

fn link_save_dns(link: &Link, line: &mut Line<'_>, dns: &[InAddrFull]) {
    line.add_all(
        dns.iter()
            .filter(|a| a.ifindex == 0 || a.ifindex == link.ifindex)
            .map(InAddrFull::to_string),
    );
}

/// What comes from the leases of DHCPv4 and DHCPv6.
fn serialize_addresses(
    line: &mut Line<'_>,
    lease: Option<(&DhcpLease, DhcpLeaseServerType)>,
    addresses6: Result<&[Ipv6Addr]>,
    fqdn6: Result<&[String]>,
) {
    if let Some((lease, what)) = lease {
        let addresses = lease.get_servers(what).unwrap_or_default();
        serialize_in_addrs(
            line.f,
            addresses,
            &mut line.space,
            Some(in4_addr_is_non_local),
        );
    }
    serialize_in6_addrs(line.f, addresses6.unwrap_or_default(), &mut line.space);
    line.add_all(fqdn6.unwrap_or_default());
}

fn link_save_dns_line(m: &Manager, link: &Rc<Link>, network: &Network, f: &mut String) {
    let mut line = Line::new(f, "DNS=");
    if let Some(dns) = &link.dns_settings.borrow().dns {
        link_save_dns(link, &mut line, dns);
        return line.end();
    }
    link_save_dns(link, &mut line, &network.dns_settings.dns);
    if let Some(b) = link_get_bearer(m, link) {
        link_save_dns(link, &mut line, &b.dns.borrow());
    }

    let (lease, lease6) = (
        link.dhcp_lease.borrow().clone(),
        link.dhcp6_lease.borrow().clone(),
    );
    // Encrypted DNS servers need not provide the unencrypted service as well, but systemd-resolved has no way to deal with those.
    if let Some(lease) = lease
        .as_ref()
        .filter(|_| link_get_use_dnr(link, NetworkConfigSource::Dhcp4))
    {
        line.add_all(dns_resolvers_to_dot_strv(
            lease.get_dnr().unwrap_or_default(),
        ));
    }
    if let Some(lease) = lease6
        .as_ref()
        .filter(|_| link_get_use_dnr(link, NetworkConfigSource::Dhcp6))
    {
        line.add_all(dns_resolvers_to_dot_strv(
            lease.get_dnr().unwrap_or_default(),
        ));
    }
    if link_get_use_dnr(link, NetworkConfigSource::NDisc) {
        for a in &*link.ndisc_dnr.borrow() {
            serialize_dnr(line.f, std::slice::from_ref(&a.data), &mut line.space);
        }
    }

    let lease = lease.filter(|_| link_get_use_dns(link, NetworkConfigSource::Dhcp4));
    let lease6 = lease6.filter(|_| link_get_use_dns(link, NetworkConfigSource::Dhcp6));
    serialize_addresses(
        &mut line,
        lease.as_deref().map(|l| (l, DhcpLeaseServerType::Dns)),
        lease6.as_ref().map_or(Err(Errno::ENODATA), |l| l.get_dns()),
        Err(Errno::ENODATA),
    );
    if link_get_use_dns(link, NetworkConfigSource::NDisc) {
        for a in &*link.ndisc_rdnss.borrow() {
            serialize_in6_addrs(line.f, &[a.data], &mut line.space);
        }
    }
    line.end();
}

fn link_save_servers(link: &Link, network: &Network, f: &mut String) {
    let (lease, lease6) = (
        link.dhcp_lease.borrow().clone(),
        link.dhcp6_lease.borrow().clone(),
    );

    let mut line = Line::new(f, "NTP=");
    if let Some(ntp) = &*link.ntp.borrow() {
        line.add_all(ntp);
    } else {
        line.add_all(&network.ntp);
        let lease = lease
            .as_deref()
            .filter(|_| link_get_use_ntp(link, NetworkConfigSource::Dhcp4));
        let lease6 = lease6
            .as_deref()
            .filter(|_| link_get_use_ntp(link, NetworkConfigSource::Dhcp6));
        serialize_addresses(
            &mut line,
            lease.map(|l| (l, DhcpLeaseServerType::Ntp)),
            lease6.map_or(Err(Errno::ENODATA), Dhcp6Lease::get_ntp_addrs),
            lease6.map_or(Err(Errno::ENODATA), Dhcp6Lease::get_ntp_fqdn),
        );
    }
    line.end();

    let mut line = Line::new(f, "SIP=");
    let lease6 = lease6.as_deref().filter(|_| network.dhcp6_use_sip);
    serialize_addresses(
        &mut line,
        lease
            .as_deref()
            .filter(|_| network.dhcp_use_sip)
            .map(|l| (l, DhcpLeaseServerType::Sip)),
        lease6.map_or(Err(Errno::ENODATA), Dhcp6Lease::get_sip_addrs),
        lease6.map_or(Err(Errno::ENODATA), Dhcp6Lease::get_sip_domains),
    );
    line.end();
}

fn serialize_config_files(f: &mut String, prefix: &str, main_config: &str, dropins: &[String]) {
    let dropins: Vec<String> = dropins.iter().map(|d| xescape(d, ":")).collect();
    *f += &format!(
        "{prefix}_FILE={main_config}\n{prefix}_FILE_DROPINS=\"{}\"\n",
        dropins.join(":")
    );
}

fn link_save_network(m: &Manager, link: &Rc<Link>, network: &Network, f: &mut String) -> Result {
    if let Some(s) = link.online_state.get() {
        *f += &format!("ONLINE_STATE={s}\n");
    }
    let range = link_required_operstate_for_online(link);
    *f += &format!(
        "REQUIRED_FOR_ONLINE={}\n\
         REQUIRED_OPER_STATE_FOR_ONLINE={}:{}\n\
         REQUIRED_FAMILY_FOR_ONLINE={}\n\
         ACTIVATION_POLICY={}\n",
        yes_no(network.required_for_online != Some(false)),
        range.min,
        range.max,
        link_required_address_family_to_string(link_required_family_for_online(link)),
        network.activation_policy.map_or("(null)", |p| p.as_str()),
    );
    serialize_config_files(f, "NETWORK", &network.filename, &network.dropins);

    link_save_dns_line(m, link, network, f);
    link_save_servers(link, network, f);
    if let Some(captive_portal) = link_get_captive_portal(link)? {
        *f += &format!("CAPTIVE_PORTAL={captive_portal}\n");
    }
    for (field, is_route) in [("DOMAINS=", false), ("ROUTE_DOMAINS=", true)] {
        let mut line = Line::new(f, field);
        line.add_all(link_domains(m, link, network, is_route));
        line.end();
    }

    let (of_link, of_network) = (link.dns_settings.borrow(), &network.dns_settings);
    // These have a default in the network, so there always is a value.
    for (field, mode) in [
        ("LLMNR", of_link.llmnr.or(of_network.llmnr)),
        ("MDNS", of_link.mdns.or(of_network.mdns)),
    ] {
        *f += &format!("{field}={}\n", mode.map_or("(null)", |m| m.as_str()));
    }
    if let Some(b) = of_link.dns_default_route.or(of_network.dns_default_route) {
        *f += &format!("DNS_DEFAULT_ROUTE={}\n", yes_no(b));
    }
    if let Some(mode) = of_link.dns_over_tls_mode.or(of_network.dns_over_tls_mode) {
        *f += &format!("DNS_OVER_TLS={mode}\n");
    }
    if let Some(mode) = of_link.dnssec_mode.or(of_network.dnssec_mode) {
        *f += &format!("DNSSEC={mode}\n");
    }
    let anchors = match &of_link.dnssec_negative_trust_anchors {
        Some(anchors) if !anchors.is_empty() => anchors,
        _ => &of_network.dnssec_negative_trust_anchors,
    };
    print_set(f, "DNSSEC_NTA=", anchors.iter().map(|n| &n.0));
    Ok(())
}

fn link_save(m: &Manager, link: &Rc<Link>) -> Result {
    if link.state_file.is_empty() || link.state.get() == LinkState::Linger {
        return Ok(());
    }
    let mut f = format!(
        "# This is private data. Do not parse.\n\
         ADMIN_STATE={}\n\
         OPER_STATE={}\n\
         CARRIER_STATE={}\n\
         ADDRESS_STATE={}\n\
         IPV4_ADDRESS_STATE={}\n\
         IPV6_ADDRESS_STATE={}\n",
        link.state.get(),
        link.operstate.get(),
        link.carrier_state.get().unwrap_or(LinkCarrierState::Off),
        link.address_state.get(),
        link.ipv4_address_state.get(),
        link.ipv6_address_state.get(),
    );
    if let Some(netdev) = link.netdev() {
        serialize_config_files(&mut f, "NETDEV", &netdev.filename, &netdev.dropins);
    }
    if let Some(network) = link.network() {
        link_save_network(m, link, &network, &mut f)?;
    }

    let indices = |links: &RefCell<IndexMap<i32, Rc<Link>>>| -> Vec<String> {
        links.borrow().keys().map(i32::to_string).collect()
    };
    print_set(&mut f, "CARRIER_BOUND_TO=", indices(&link.bound_to_links));
    print_set(&mut f, "CARRIER_BOUND_BY=", indices(&link.bound_by_links));
    link_serialize_dhcp6_client(link, &mut f)?;

    write_state_file(&link.state_file, &f)
}

/// Remembers that the files about the link and the network as a whole have to be written anew.
pub fn link_dirty(m: &mut Manager, link: &Rc<Link>) {
    // Then they are going to be removed.
    if m.state.get() == ManagerState::Stopped {
        return;
    }
    m.dirty = true;
    if link.state.get() != LinkState::Linger {
        m.dirty_links
            .entry(link.ifindex)
            .or_insert_with(|| Rc::clone(link));
    }
}

pub fn link_clean(m: &mut Manager, link: &Rc<Link>) {
    if m.dirty_links
        .get(&link.ifindex)
        .is_some_and(|l| Rc::ptr_eq(l, link))
    {
        m.dirty_links.shift_remove(&link.ifindex);
    }
}

pub fn link_save_and_clean_full(
    m: &mut Manager,
    link: &Rc<Link>,
    also_save_manager: bool,
) -> Result {
    let r = if also_save_manager {
        manager_save(m)
    } else {
        Ok(())
    };
    link_save(m, link)?;
    link_clean(m, link);
    r
}

pub fn link_save_and_clean(m: &mut Manager, link: &Rc<Link>) -> Result {
    link_save_and_clean_full(m, link, false)
}

pub fn manager_clean_all(m: &mut Manager) -> Result {
    let mut ret = Ok(());
    if m.dirty
        && let Err(e) = manager_save(m)
    {
        ret = Err(log_warning_errno!(
            e,
            "Failed to update state file {}, ignoring",
            m.state_file
        ));
    }
    for link in m.dirty_links.values().cloned().collect::<Vec<_>>() {
        if let Err(e) = link_save_and_clean(m, &link) {
            log_link_warning_errno!(
                link,
                e,
                "Failed to update link state file {}, ignoring",
                link.state_file
            );
            ret = ret.and(Err(e));
        }
    }
    ret
}
