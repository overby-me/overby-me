//! Additional scopes for classic DNS, which are configured by `.dns-delegate` files and belong to no link.

use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_many,
    config_parse_tristate, config_parse_unsigned,
};
use sd_basic::constants::conf_paths;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::path_util::path_extract_filename;
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{conf_log_errno_field, config_items};
use sd_dns::resolve_util::dns_server_address_valid;

use crate::conf::ResolveConfigSource;
use crate::dns_cache::dns_cache_flush;
use crate::dns_scope::{DnsScopeOrigin, dns_scope_free, dns_scope_new};
use crate::dns_search_domain::{
    DnsSearchDomainType, dns_search_domain_find, dns_search_domain_move_back_and_unmark,
    dns_search_domain_new, dns_search_domain_unlink_all,
};
use crate::dns_server::{
    DnsServerType, dns_server_find, dns_server_move_back_and_unmark, dns_server_new,
    dns_server_ref, dns_server_string_full, dns_server_unlink_all, dns_server_unref,
    parse_search_domain,
};
use crate::prelude::*;

pub const DELEGATE_SEARCH_DOMAINS_MAX: usize = 1024;
pub const DELEGATE_DNS_SERVERS_MAX: usize = 256;

const DNS_DELEGATES_MAX: usize = 4096;

#[derive(Default)]
pub struct DnsDelegate {
    pub id: String,

    pub dns_servers: List<DnsServer>,
    pub current_dns_server: Ptr<DnsServer>,

    pub search_domains: List<DnsSearchDomain>,

    pub default_route: Cell<Option<bool>>,

    pub fwmark: Cell<u32>,

    pub scope: Ptr<DnsScope>,
}

pub fn dns_delegate_new(m: &mut Manager, id: &str) -> Result<Rc<DnsDelegate>> {
    if m.delegates.len() >= DNS_DELEGATES_MAX {
        return Err(Errno::E2BIG);
    }
    if m.delegates.contains_key(id) {
        return Err(Errno::EEXIST);
    }

    let d = Rc::new(DnsDelegate {
        id: id.to_owned(),
        ..Default::default()
    });
    let scope = dns_scope_new(
        m,
        DnsScopeOrigin::Delegate,
        None,
        Some(&d),
        DnsProtocol::Dns,
        AF_UNSPEC,
    )?;
    d.scope.set(Some(scope));
    m.delegates.insert(d.id.clone(), d.clone());

    log_debug!("New delegate '{id}'.");
    Ok(d)
}

pub fn dns_delegate_free(m: &mut Manager, d: &Rc<DnsDelegate>) {
    log_debug!("Removing delegate '{}'.", d.id);

    dns_server_unlink_all(m, d.dns_servers.to_vec());
    dns_search_domain_unlink_all(m, d.search_domains.to_vec());
    if let Some(s) = d.scope.get() {
        dns_scope_free(m, &s);
        d.scope.set(None);
    }
    m.delegates.shift_remove(&d.id);
}

pub fn dns_delegate_set_dns_server(
    m: &mut Manager,
    d: &Rc<DnsDelegate>,
    s: Option<&Rc<DnsServer>>,
) {
    if same(d.current_dns_server.get().as_ref(), s) {
        return;
    }
    if let Some(s) = s {
        log_debug!(
            "Switching delegate '{}' to DNS server {}.",
            d.id,
            dns_server_string_full(s)
        );
    }
    if let Some(old) = d.current_dns_server.set(s.map(dns_server_ref)) {
        dns_server_unref(m, old);
    }

    // What is in the cache stays useful if stale records may be served.
    if let Some(scope) = d.scope.get()
        && m.stale_retention_usec == 0
    {
        dns_cache_flush(&mut scope.cache.borrow_mut());
    }
}

pub fn dns_delegate_get_dns_server(m: &mut Manager, d: &Rc<DnsDelegate>) -> Option<Rc<DnsServer>> {
    if d.current_dns_server.is_none() {
        dns_delegate_set_dns_server(m, d, d.dns_servers.first().as_ref());
    }
    d.current_dns_server.get()
}

/// If there are issues with a server, switch to the next one, round robin. `if_current` is the one that was used at the beginning of
/// an operation: if we switched away from it already, that was once for this operation and is enough.
pub fn dns_delegate_next_dns_server(
    m: &mut Manager,
    d: &Rc<DnsDelegate>,
    if_current: Option<&Rc<DnsServer>>,
) {
    let Some(current) = d.current_dns_server.get() else {
        // One is picked lazily the next time a DNS server is needed.
        return;
    };
    if if_current.is_some_and(|s| !Rc::ptr_eq(s, &current)) {
        return;
    }
    // One that was unlinked has no next one, start from the beginning of the list then.
    let next = d
        .dns_servers
        .next(&current)
        .or_else(|| d.dns_servers.first());
    dns_delegate_set_dns_server(m, d, next.as_ref());
}

const SUFFIX: &str = ".dns-delegate";

fn dns_delegate_search_dirs() -> Vec<String> {
    conf_paths("systemd/dns-delegate.d")
}

fn dns_delegate_load(m: &mut Manager, path: &str) -> Result {
    let name = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{path}'"))?;
    let Some(id) = name.strip_suffix(SUFFIX) else {
        log_error!("DNS delegate file name does not end in {SUFFIX}, refusing: {name}");
        return Err(Errno::EINVAL);
    };
    if !string_is_safe(id, StringSafeFlags::empty()) {
        log_error!("DNS delegate file name is invalid, refusing: {name}");
        return Err(Errno::EINVAL);
    }

    let d = dns_delegate_new(m, id)
        .map_err(|e| log_error_errno!(e, "Failed to allocate delegate '{id}'"))?;

    let dirs = dns_delegate_search_dirs();
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let r = config_parse_many(
        &[path.to_owned()],
        &dirs,
        &format!("{name}.d"),
        Some(&["Delegate"]),
        &config_item_perf_lookup(resolved_dns_delegate_gperf_lookup),
        ConfigParseFlags::empty(),
        &mut DelegateConfig { m, d: d.clone() },
    );
    if let Err(e) = r {
        dns_delegate_free(m, &d);
        return Err(e);
    }
    log_info!("Successfully loaded delegate '{}'.", d.id);
    Ok(())
}

pub fn manager_load_delegates(m: &mut Manager) -> Result {
    let dirs = dns_delegate_search_dirs();
    let files = conf_files_list_strv(Some(SUFFIX), None, ConfFilesFlags::WARN, &dirs)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate {SUFFIX} files"))?;
    for f in files {
        let _ = dns_delegate_load(m, &f);
    }
    Ok(())
}

/// What the parsers of a delegate's file work on: servers and domains register with the manager.
pub struct DelegateConfig<'a> {
    pub m: &'a mut Manager,
    pub d: Rc<DnsDelegate>,
}

config_items! {
    /// `resolved-dns-delegate-gperf.gperf`
    fn resolved_dns_delegate_gperf_lookup<'a>(s: &mut DelegateConfig<'a>) {
        "Delegate.DNS": config_parse_delegate_dns_servers;
        "Delegate.Domains": config_parse_delegate_domains;
        "Delegate.DefaultRoute": |c, s| in_cell(&s.d.default_route, |v| config_parse_tristate(c, v));
        "Delegate.FirewallMark": |c, s| in_cell(&s.d.fwmark, |v| config_parse_unsigned(c, v));
    }
}

fn in_cell<T: Copy>(cell: &Cell<T>, parse: impl FnOnce(&mut T) -> Result<bool>) -> Result<bool> {
    let mut v = cell.get();
    let r = parse(&mut v);
    cell.set(v);
    r
}

pub fn config_parse_delegate_dns_servers(
    c: &ParseContext<'_>,
    data: &mut DelegateConfig<'_>,
) -> Result<bool> {
    let DelegateConfig { m, d } = data;
    if c.rvalue.is_empty() {
        dns_server_unlink_all(m, d.dns_servers.to_vec());
        return Ok(false);
    }

    let warn = |e: Errno, s: &str| {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse DNS server string '{s}', ignoring."
        );
    };
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(false),
            Err(e) => {
                warn(e, p.unwrap_or_default());
                return Ok(false);
            }
        };
        let a = match in_addr_port_ifindex_name_from_string_auto(&word) {
            Ok(a) => a,
            Err(e) => {
                warn(e, &word);
                continue;
            }
        };

        // Silently filter out 0.0.0.0, 127.0.0.53, 127.0.0.54 (our own stub DNS listener).
        if !dns_server_address_valid(a.address) {
            continue;
        }
        // By default, the port number is determined with the feature level. See dns_transaction_port() and dns_server_port().
        let port = if matches!(a.port, 53 | 853) {
            0
        } else {
            a.port
        };

        let name = a.server_name.as_deref();
        if let Some(s) = dns_server_find(&d.dns_servers, a.address, port, a.ifindex, name) {
            // Without the mark it is not one that ceased to exist.
            dns_server_move_back_and_unmark(m, &s);
            continue;
        }
        dns_server_new(
            m,
            DnsServerType::Delegate,
            None,
            Some(d),
            a.address,
            port,
            a.ifindex,
            name,
            ResolveConfigSource::File,
        )
        .map_err(|e| log_error_errno!(e, "Failed to add DNS server"))?;
    }
}

pub fn config_parse_delegate_domains(
    c: &ParseContext<'_>,
    data: &mut DelegateConfig<'_>,
) -> Result<bool> {
    let DelegateConfig { m, d } = data;
    if c.rvalue.is_empty() {
        dns_search_domain_unlink_all(m, d.search_domains.to_vec());
        return Ok(false);
    }

    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse search domains string '{}', ignoring.",
                    p.unwrap_or_default()
                );
                return Ok(false);
            }
        };
        let (name, route_only) = parse_search_domain(&word);
        let found = dns_search_domain_find(&d.search_domains, name)
            .map_err(|e| log_error_errno!(e, "Failed to find search domain"))?;
        let domain = match found {
            Some(domain) => {
                dns_search_domain_move_back_and_unmark(m, &domain);
                domain
            }
            None => dns_search_domain_new(m, DnsSearchDomainType::Delegate, None, Some(d), name)?,
        };
        domain.route_only.set(route_only);
    }
}

#[cfg(test)]
#[path = "tests/dns_delegate.rs"]
mod tests;
