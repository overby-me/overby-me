//! `src/shared/resolve-util.c`: settings of resolved that `.network` files have as well.

use std::net::{IpAddr, Ipv4Addr};

use sd_basic::Result;
use sd_basic::conf_parser::{ParseContext, config_parse_enum};
use sd_basic::config::LIBEXECDIR;
use sd_basic::const_concat;
use sd_basic::in_addr_util::in_addr_is_null;
use sd_basic::string_table;

/// Where the full stub listens, the one that does LLMNR, mDNS and so on.
pub const INADDR_DNS_STUB: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 53);
/// Where the stub listens that only passes on.
pub const INADDR_DNS_PROXY_STUB: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 54);
/// Always the local hostname, while 127.0.0.1 is "localhost".
pub const INADDR_LOCALADDRESS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// What was learnt about the uplinks: servers and domains.
pub const PRIVATE_UPLINK_RESOLV_CONF: &str = "/run/systemd/resolve/resolv.conf";
/// The domains of the uplinks, with the address of the stub.
pub const PRIVATE_STUB_RESOLV_CONF: &str = "/run/systemd/resolve/stub-resolv.conf";
/// Only the address of the stub, and never written.
pub const PRIVATE_STATIC_RESOLV_CONF: &str = const_concat!(LIBEXECDIR, "/resolv.conf");

string_table! {
    pub enum DnsCacheMode { No = "no", Yes = "yes", NoNegative = "no-negative" }
}

string_table! {
    /// Compared by size: what a link and the whole system support is the lesser of both.
    pub enum ResolveSupport { No = "no", Resolve = "resolve", Yes = "yes" }
}

string_table! {
    pub enum DnssecMode {
        No = "no",
        /// Validate if the server supports it. Whoever can pretend that it does not can turn it off.
        AllowDowngrade = "allow-downgrade",
        /// Rather fail than go without.
        Yes = "yes",
    }
}

string_table! {
    pub enum DnsOverTlsMode {
        No = "no",
        /// Fall back to a connection without encryption.
        Opportunistic = "opportunistic",
        /// Certificates have to be valid as well.
        Yes = "yes",
    }
}

pub fn dns_cache_mode_from_string(s: &str) -> Option<DnsCacheMode> {
    DnsCacheMode::from_string_with_boolean(s, DnsCacheMode::Yes)
}

pub fn resolve_support_from_string(s: &str) -> Option<ResolveSupport> {
    ResolveSupport::from_string_with_boolean(s, ResolveSupport::Yes)
}

pub fn dnssec_mode_from_string(s: &str) -> Option<DnssecMode> {
    DnssecMode::from_string_with_boolean(s, DnssecMode::Yes)
}

pub fn dns_over_tls_mode_from_string(s: &str) -> Option<DnsOverTlsMode> {
    DnsOverTlsMode::from_string_with_boolean(s, DnsOverTlsMode::Yes)
}

macro_rules! define_config_parse_enum {
    ($($name:ident, $from_string:ident -> $type:ty;)+) => { $(
        #[track_caller]
        pub fn $name<T: From<$type>>(c: &ParseContext<'_>, data: &mut T) -> Result<bool> {
            config_parse_enum(c, data, |s| $from_string(s).map(T::from))
        }
    )+ };
}

// Into the enum itself, or into an `Option` of it for a setting that can be unset.
define_config_parse_enum! {
    config_parse_resolve_support, resolve_support_from_string -> ResolveSupport;
    config_parse_dnssec_mode, dnssec_mode_from_string -> DnssecMode;
    config_parse_dns_over_tls_mode, dns_over_tls_mode_from_string -> DnsOverTlsMode;
    config_parse_dns_cache_mode, dns_cache_mode_from_string -> DnsCacheMode;
}

/// Neither no address nor the one of our own stub.
pub fn dns_server_address_valid(a: IpAddr) -> bool {
    !in_addr_is_null(a) && a != INADDR_DNS_STUB && a != INADDR_DNS_PROXY_STUB
}

#[cfg(test)]
#[path = "tests/resolve_util.rs"]
mod tests;
