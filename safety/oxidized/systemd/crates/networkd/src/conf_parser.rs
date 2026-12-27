//! What `src/shared/conf-parser.c` has beyond the module of sd-basic, which cannot check names of DNS.

use libsystemd_network::dns_domain::dns_name_is_valid;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::in_addr_prefix_util;
use sd_basic::in_addr_util::InAddrPrefix;

use crate::prelude::*;

/// The empty string removes the value.
pub fn config_parse_dns_name(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = None;
        return Ok(true);
    }
    if !dns_name_is_valid(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Specified invalid DNS domain name, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *data = Some(c.rvalue.into());
    Ok(true)
}

/// A name that is valid for Linux and DNS. The empty string removes the value.
pub fn config_parse_hostname(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    if !c.rvalue.is_empty() && !hostname_is_valid(c.rvalue, ValidHostnameFlags::empty()) {
        conf_log!(
            c,
            LOG_WARNING,
            "Specified invalid hostname, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    config_parse_dns_name(c, data)
}

/// `ltype` is the address family. The empty string removes all of them.
pub fn config_parse_in_addr_prefixes(
    c: &ParseContext<'_>,
    data: &mut IndexSet<InAddrPrefix>,
) -> Result<bool> {
    let section = c.section.unwrap_or_default();
    in_addr_prefix_util::config_parse_in_addr_prefixes(
        c.at(),
        section,
        c.lvalue,
        c.ltype,
        c.rvalue,
        data,
    );
    Ok(true)
}
