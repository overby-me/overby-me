//! `src/shared/resolve-util.c`: the modes of systemd-resolved that .network files set.

use sd_basic::conf_parser::{ParseContext, config_parse_enum};
use sd_basic::{Result, string_table};

string_table! {
    /// In ascending order.
    pub enum ResolveSupport {
        No = "no",
        Resolve = "resolve",
        Yes = "yes",
    }
}

string_table! {
    pub enum DnssecMode {
        No = "no",
        AllowDowngrade = "allow-downgrade",
        Yes = "yes",
    }
}

string_table! {
    pub enum DnsOverTlsMode {
        No = "no",
        Opportunistic = "opportunistic",
        Yes = "yes",
    }
}

pub fn config_parse_resolve_support(
    c: &ParseContext<'_>,
    data: &mut Option<ResolveSupport>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        ResolveSupport::from_string_with_boolean(s, ResolveSupport::Yes).map(Some)
    })
}

pub fn config_parse_dnssec_mode(
    c: &ParseContext<'_>,
    data: &mut Option<DnssecMode>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        DnssecMode::from_string_with_boolean(s, DnssecMode::Yes).map(Some)
    })
}

pub fn config_parse_dns_over_tls_mode(
    c: &ParseContext<'_>,
    data: &mut Option<DnsOverTlsMode>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        DnsOverTlsMode::from_string_with_boolean(s, DnsOverTlsMode::Yes).map(Some)
    })
}
