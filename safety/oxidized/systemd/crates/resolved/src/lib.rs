//! What systemd-resolved consists of: the resolver for classic DNS, DNS-over-TLS, DNSSEC, LLMNR and mDNS, with its interfaces on
//! the bus, by Varlink, and as a DNS server on the local host.

#[macro_use]
pub mod log_macros;

pub mod bus;
pub mod conf;
pub mod dns_browse_services;
pub mod dns_cache;
pub mod dns_delegate;
pub mod dns_delegate_bus;
pub mod dns_dnssec;
pub mod dns_dnssec_crypto;
pub mod dns_query;
pub mod dns_scope;
pub mod dns_search_domain;
pub mod dns_server;
pub mod dns_stream;
pub mod dns_stub;
pub mod dns_synthesize;
pub mod dns_transaction;
pub mod dns_trust_anchor;
pub mod dns_zone;
pub mod dnssd;
pub mod dnssd_bus;
pub mod dnstls;
pub mod etc_hosts;
pub mod forward;
pub mod hook;
pub mod link;
pub mod link_bus;
pub mod list;
pub mod llmnr;
pub mod manager;
pub mod mdns;
pub mod prelude;
pub mod resolv_conf;
pub mod socket_graveyard;
pub mod ssl_util;
pub mod static_records;
pub mod timeouts;
pub mod util;
pub mod varlink;
