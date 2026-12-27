//! `resolved.conf` and what overrides it.

use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_bool, config_parse_enum,
    config_parse_sec, config_parse_standard_file_with_dropins, config_parse_unsigned_bounded,
};
use sd_basic::creds_util::read_credential_strings_many;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse, proc_cmdline_value_missing};
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;
use sd_basic::{conf_log, conf_log_errno, config_items};
use sd_dns::dns_type::dns_type_from_string;
use sd_dns::resolve_util::{
    config_parse_dns_cache_mode, config_parse_dns_over_tls_mode, config_parse_dnssec_mode,
    config_parse_resolve_support,
};

use crate::dns_cache::CACHE_MAX_UPPER_LIMIT;
use crate::dns_search_domain::dns_search_domain_unlink_all;
use crate::dns_server::{
    DnsServerType, dns_server_unlink_all, manager_parse_dns_server_string_and_warn,
    manager_parse_search_domains_and_warn,
};
use crate::dns_stub::{DnsStubListenerMode, dns_stub_listener_extra_new};
use crate::manager::manager_free_extra_stub_listeners;
use crate::prelude::*;

/// `-Ddns-servers=`, as upstream builds it.
const DNS_SERVERS: &str = "1.1.1.1#one.one.one.one 8.8.8.8#dns.google 9.9.9.9#dns.quad9.net \
    1.0.0.1#one.one.one.one 8.8.4.4#dns.google 149.112.112.112#dns.quad9.net \
    2606:4700:4700::1111#one.one.one.one 2001:4860:4860::8888#dns.google 2620:fe::fe#dns.quad9.net \
    2606:4700:4700::1001#one.one.one.one 2001:4860:4860::8844#dns.google 2620:fe::9#dns.quad9.net";

/// Where a DNS server or a service comes from. Those by the bus survive a reload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResolveConfigSource {
    #[default]
    File,
    Networkd,
    Dbus,
}

const SYSTEM: i32 = DnsServerType::System as i32;
const FALLBACK: i32 = DnsServerType::Fallback as i32;

config_items! {
    /// `resolved-gperf.gperf`
    pub fn resolved_gperf_lookup(m: &mut Manager) {
        "Resolve.DNS": config_parse_dns_servers, SYSTEM;
        "Resolve.FallbackDNS": config_parse_dns_servers, FALLBACK;
        "Resolve.Domains": config_parse_search_domains;
        "Resolve.LLMNR": config_parse_resolve_support => m.llmnr_support;
        "Resolve.MulticastDNS": config_parse_resolve_support => m.mdns_support;
        "Resolve.DNSSEC": config_parse_dnssec_mode => m.dnssec_mode;
        "Resolve.DNSOverTLS": config_parse_dns_over_tls_mode => m.dns_over_tls_mode;
        "Resolve.Cache": config_parse_dns_cache_mode => m.enable_cache;
        "Resolve.DNSStubListener": config_parse_dns_stub_listener_mode => m.dns_stub_listener_mode;
        "Resolve.ReadEtcHosts": config_parse_bool => m.read_etc_hosts;
        "Resolve.ReadStaticRecords": config_parse_bool => m.read_static_records;
        "Resolve.ResolveUnicastSingleLabel": config_parse_bool => m.resolve_unicast_single_label;
        "Resolve.DNSStubListenerExtra": config_parse_dns_stub_listener_extra;
        "Resolve.CacheFromLocalhost": config_parse_bool => m.cache_from_localhost;
        "Resolve.DNSCacheSize": config_parse_dns_cache_max, DnsProtocol::Dns as i32 => m.cache_max;
        "Resolve.MulticastDNSCacheSize": config_parse_dns_cache_max, DnsProtocol::Mdns as i32 => m.cache_max;
        "Resolve.LLMNRCacheSize": config_parse_dns_cache_max, DnsProtocol::Llmnr as i32 => m.cache_max;
        "Resolve.StaleRetentionSec": config_parse_sec => m.stale_retention_usec;
        "Resolve.RefuseRecordTypes": config_parse_record_types => m.refuse_record_types;
    }
}

/// `c.ltype` is the [`DnsServerType`], either of the system or the fallback ones.
pub fn config_parse_dns_servers(c: &ParseContext<'_>, m: &mut Manager) -> Result<bool> {
    let type_ = DnsServerType::ALL[c.ltype as usize];
    if c.rvalue.is_empty() {
        unlink_dns_servers(m, type_);
    } else if manager_parse_dns_server_string_and_warn(m, type_, c.rvalue).is_err() {
        conf_log!(
            c,
            LOG_WARNING,
            "Failed to parse DNS server string '{}', ignoring.",
            c.rvalue
        );
        return Ok(false);
    }

    // A manual setting replaces /etc/resolv.conf or what is built in.
    match type_ {
        DnsServerType::Fallback => m.need_builtin_fallbacks = false,
        _ => m.read_resolv_conf = false,
    }
    Ok(false)
}

fn unlink_dns_servers(m: &mut Manager, type_: DnsServerType) {
    let servers = match type_ {
        DnsServerType::Fallback => m.fallback_dns_servers.to_vec(),
        _ => m.dns_servers.to_vec(),
    };
    dns_server_unlink_all(m, servers);
}

fn unlink_search_domains(m: &mut Manager) {
    let domains = m.search_domains.to_vec();
    dns_search_domain_unlink_all(m, domains);
}

pub fn config_parse_search_domains(c: &ParseContext<'_>, m: &mut Manager) -> Result<bool> {
    if c.rvalue.is_empty() {
        unlink_search_domains(m);
    } else if manager_parse_search_domains_and_warn(m, c.rvalue).is_err() {
        conf_log!(
            c,
            LOG_WARNING,
            "Failed to parse search domains string '{}', ignoring.",
            c.rvalue
        );
        return Ok(false);
    }

    // A manual setting replaces /etc/resolv.conf.
    m.read_resolv_conf = false;
    Ok(false)
}

pub fn config_parse_dns_stub_listener_mode(
    c: &ParseContext<'_>,
    data: &mut DnsStubListenerMode,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        DnsStubListenerMode::from_string_with_boolean(s, DnsStubListenerMode::Yes)
    })
}

pub fn config_parse_dns_stub_listener_extra(c: &ParseContext<'_>, m: &mut Manager) -> Result<bool> {
    if c.rvalue.is_empty() {
        manager_free_extra_stub_listeners(m);
        return Ok(false);
    }

    let (mode, p) = if let Some(p) = c.rvalue.strip_prefix("udp:") {
        (DnsStubListenerMode::Udp, p)
    } else if let Some(p) = c.rvalue.strip_prefix("tcp:") {
        (DnsStubListenerMode::Tcp, p)
    } else {
        (DnsStubListenerMode::Yes, c.rvalue)
    };
    // Neither an interface nor a name has a meaning here.
    let r = if p.contains(['%', '#']) {
        Err(Errno::EINVAL)
    } else {
        in_addr_port_ifindex_name_from_string_auto(p)
    };
    let a = match r {
        Ok(a) => a,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse address in {}={}, ignoring assignment",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    let stub = dns_stub_listener_extra_new(mode, a.address, a.port);
    if m.dns_extra_stub_listeners.contains(&stub) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            Errno::EEXIST,
            "Failed to store {}={}, ignoring assignment",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    m.dns_extra_stub_listeners.insert(stub);
    Ok(false)
}

/// `c.ltype` is the [`DnsProtocol`].
pub fn config_parse_dns_cache_max(
    c: &ParseContext<'_>,
    data: &mut [u32; DnsProtocol::COUNT],
) -> Result<bool> {
    let max = &mut data[c.ltype as usize];
    config_parse_unsigned_bounded(c, 0, CACHE_MAX_UPPER_LIMIT, true, max)
}

pub fn config_parse_record_types(c: &ParseContext<'_>, data: &mut IndexSet<u16>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(true);
    }

    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(true),
            Err(e) => return c.parse_error(e),
        };
        match dns_type_from_string(&word) {
            Some(t) => drop(data.insert(t)),
            None => conf_log!(c, LOG_WARNING, "Invalid DNS record type, ignoring: {word}"),
        }
    }
}

/// Only if there is nothing in the configuration files.
fn read_credentials(m: &mut Manager) {
    if !m.read_resolv_conf {
        return;
    }

    let mut values = [None, None];
    let names = ["network.dns", "network.search_domains"];
    if let Err(e) = read_credential_strings_many(names, &mut values) {
        log_warning_errno!(e, "Failed to read credentials, ignoring");
    }
    let [dns, domains] = values;

    if let Some(dns) = dns {
        if manager_parse_dns_server_string_and_warn(m, DnsServerType::System, &dns).is_err() {
            log_warning!("Failed to parse credential network.dns '{dns}', ignoring.");
        }
        m.read_resolv_conf = false;
    }
    if let Some(domains) = domains {
        if manager_parse_search_domains_and_warn(m, &domains).is_err() {
            log_warning!(
                "Failed to parse credential network.search_domains '{domains}', ignoring."
            );
        }
        m.read_resolv_conf = false;
    }
}

/// Overrides everything else. The names are those that others, for example dracut, know as well.
fn read_proc_cmdline(m: &mut Manager) {
    // The first of several settings clears the list, so that the others add to it.
    let mut dns_server_unlinked = false;
    let mut search_domain_unlinked = false;

    let r = proc_cmdline_parse(
        |key, value| {
            if !matches!(key, "nameserver" | "domain") || proc_cmdline_value_missing(key, value) {
                return Ok(());
            }
            let value = value.unwrap_or_default();
            if key == "nameserver" {
                if !dns_server_unlinked {
                    unlink_dns_servers(m, DnsServerType::System);
                    dns_server_unlinked = true;
                }
                if manager_parse_dns_server_string_and_warn(m, DnsServerType::System, value)
                    .is_err()
                {
                    log_warning!("Failed to parse DNS server string '{value}', ignoring.");
                }
            } else {
                if !search_domain_unlinked {
                    unlink_search_domains(m);
                    search_domain_unlinked = true;
                }
                if manager_parse_search_domains_and_warn(m, value).is_err() {
                    log_warning!(
                        "Failed to parse credential provided search domain string '{value}', ignoring."
                    );
                }
            }
            m.read_resolv_conf = false;
            Ok(())
        },
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to read kernel command line, ignoring");
    }
}

pub fn manager_parse_config_file(m: &mut Manager) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/resolved.conf",
        Some(&["Resolve"]),
        &config_item_perf_lookup(resolved_gperf_lookup),
        ConfigParseFlags::WARN,
        m,
    )?;

    read_credentials(m);
    read_proc_cmdline(m);

    if m.need_builtin_fallbacks {
        manager_parse_dns_server_string_and_warn(m, DnsServerType::Fallback, DNS_SERVERS)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/conf.rs"]
mod tests;
