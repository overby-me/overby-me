//! What is to be used of the DNS servers and domains that a network has, and which ones were configured.

use std::hash::{Hash, Hasher};
use std::ops::Deref;

use libsystemd_network::dns_domain::{
    DnsLabelFlags, dns_label_unescape, dns_name_equal, dns_name_is_root, dns_name_is_valid,
    dns_name_normalize,
};
use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::hostname_util::is_localhost;
use sd_basic::socket_netlink::{InAddrFull, in_addr_port_ifindex_name_from_string_auto};
use sd_basic::string_table;

use crate::forward::*;
use crate::prelude::*;

string_table! {
    pub enum UseDomains {
        No = "no",
        Yes = "yes",
        /// Only for routing.
        Route = "route",
    }
}

/// The settings of a .network file.
#[derive(Default)]
pub struct NetworkDnsSettings {
    pub dns: Vec<InAddrFull>,
    pub search_domains: DnsNameSet,
    pub route_domains: DnsNameSet,
    pub dns_default_route: Option<bool>,
    pub llmnr: Option<ResolveSupport>,
    pub mdns: Option<ResolveSupport>,
    pub dnssec_mode: Option<DnssecMode>,
    pub dns_over_tls_mode: Option<DnsOverTlsMode>,
    pub dnssec_negative_trust_anchors: DnsNameSet,
}

/// What was set at runtime instead, where it is not `None`.
#[derive(Default)]
pub struct LinkDnsSettings {
    pub dns: Option<Vec<InAddrFull>>,
    pub search_domains: Option<DnsNameSet>,
    pub route_domains: Option<DnsNameSet>,
    pub dns_default_route: Option<bool>,
    pub llmnr: Option<ResolveSupport>,
    pub mdns: Option<ResolveSupport>,
    pub dnssec_mode: Option<DnssecMode>,
    pub dns_over_tls_mode: Option<DnsOverTlsMode>,
    pub dnssec_negative_trust_anchors: Option<DnsNameSet>,
}

/// A domain name. It is equal to one that differs in case, or in how it is escaped.
#[derive(Clone, Debug)]
pub struct DnsName(pub String);

pub type DnsNameSet = IndexSet<DnsName>;

impl Deref for DnsName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl PartialEq for DnsName {
    fn eq(&self, other: &Self) -> bool {
        dns_name_equal(self, other).unwrap_or_else(|_| self.0 == other.0)
    }
}

impl Eq for DnsName {}

impl Hash for DnsName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let mut p = self.0.as_str();
        while let Ok(label) = dns_label_unescape(&mut p, DnsLabelFlags::empty()) {
            label.to_ascii_lowercase().hash(state);
            if label.is_empty() {
                return;
            }
        }
        p.hash(state);
    }
}

pub fn link_get_use_domains(m: &Manager, link: &Link, proto: NetworkConfigSource) -> UseDomains {
    let Some(n) = link.network() else {
        return UseDomains::No;
    };
    let (network, compat, manager) = match proto {
        NetworkConfigSource::Dhcp4 => (
            n.dhcp_use_domains,
            n.compat_dhcp_use_domains,
            m.dhcp_use_domains,
        ),
        NetworkConfigSource::Dhcp6 => (
            n.dhcp6_use_domains,
            n.compat_dhcp_use_domains,
            m.dhcp6_use_domains,
        ),
        _ => (n.ndisc_use_domains, None, m.ndisc_use_domains),
    };
    network
        .or(compat)
        .or(n.use_domains)
        .or(manager)
        .or(m.use_domains)
        .unwrap_or(UseDomains::No)
}

pub fn link_get_use_dns(link: &Link, proto: NetworkConfigSource) -> bool {
    let Some(n) = link.network() else {
        return false;
    };
    let (network, compat) = match proto {
        NetworkConfigSource::Dhcp4 => (n.dhcp_use_dns, n.compat_dhcp_use_dns),
        NetworkConfigSource::Dhcp6 => (n.dhcp6_use_dns, n.compat_dhcp_use_dns),
        _ => (n.ndisc_use_dns, None),
    };
    network.or(compat).unwrap_or(true)
}

pub fn link_get_use_dnr(link: &Link, proto: NetworkConfigSource) -> bool {
    let Some(n) = link.network() else {
        return false;
    };
    let network = match proto {
        NetworkConfigSource::Dhcp4 => n.dhcp_use_dnr,
        NetworkConfigSource::Dhcp6 => n.dhcp6_use_dnr,
        _ => n.ndisc_use_dnr,
    };
    // It is only another way in which a server tells about DNS.
    network.unwrap_or_else(|| link_get_use_dns(link, proto))
}

/// Calls `f` for every word, until the quoting is broken, about which `message` complains.
pub fn for_each_word(c: &ParseContext<'_>, message: &str, mut f: impl FnMut(&str)) -> Result<bool> {
    let mut p = Some(c.rvalue);
    loop {
        match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => f(&word),
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno_field!(c, LOG_WARNING, e, "{message}, ignoring: {}", c.rvalue);
                return Ok(false);
            }
        }
    }
}

pub fn config_parse_domains(
    c: &ParseContext<'_>,
    settings: &mut NetworkDnsSettings,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        settings.search_domains.clear();
        settings.route_domains.clear();
        return Ok(false);
    }
    for_each_word(c, "Failed to extract search or route domain", |w| {
        let route = w.strip_prefix('~');
        let domain = route.unwrap_or(w);
        if dns_name_is_root(domain) || domain == "*" {
            // Everything is only of use for routing.
            settings.route_domains.insert(DnsName(".".into()));
            return;
        }
        let domain = match dns_name_normalize(domain, DnsLabelFlags::empty()) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "'{domain}' is not a valid domain name, ignoring."
                );
                return;
            }
        };
        if is_localhost(&domain) {
            conf_log!(
                c,
                LOG_WARNING,
                "'localhost' domain may not be configured as search or route domain, ignoring assignment: {domain}"
            );
            return;
        }
        let domains = if route.is_some() {
            &mut settings.route_domains
        } else {
            &mut settings.search_domains
        };
        domains.insert(DnsName(domain));
    })
}

pub fn config_parse_dns(c: &ParseContext<'_>, servers: &mut Vec<InAddrFull>) -> Result<bool> {
    if c.rvalue.is_empty() {
        servers.clear();
        return Ok(false);
    }
    for_each_word(
        c,
        "Invalid syntax",
        |w| match in_addr_port_ifindex_name_from_string_auto(w) {
            Ok(mut dns) => {
                // The default ports, with and without TLS.
                if matches!(dns.port, 53 | 853) {
                    dns.port = 0;
                }
                servers.push(dns);
            }
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse dns server address, ignoring: {w}"
                );
            }
        },
    )
}

pub fn config_parse_dnssec_negative_trust_anchors(
    c: &ParseContext<'_>,
    nta: &mut DnsNameSet,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        nta.clear();
        return Ok(false);
    }
    for_each_word(c, "Failed to extract negative trust anchor domain", |w| {
        if dns_name_is_valid(w) {
            nta.insert(DnsName(w.into()));
        } else {
            conf_log!(c, LOG_WARNING, "{w} is not a valid domain name, ignoring.");
        }
    })
}

pub fn config_parse_use_domains(
    c: &ParseContext<'_>,
    data: &mut Option<UseDomains>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        UseDomains::from_string_with_boolean(s, UseDomains::Yes).map(Some)
    })
}

#[cfg(test)]
#[path = "tests/dns.rs"]
mod tests;
