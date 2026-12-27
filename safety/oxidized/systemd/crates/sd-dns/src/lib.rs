//! Names, records, messages and settings of DNS, which `src/shared` has for resolved, its clients and its hooks.
//!
//! Where C shares an object by counting references, there is an `Rc` here: [`dns_rr::DnsResourceKey`],
//! [`dns_rr::DnsResourceRecord`], [`dns_packet::DnsPacket`]. A [`dns_question::DnsQuestion`] and a
//! [`dns_answer::DnsAnswer`] are values which share their contents until they are changed.

pub mod dns_answer;
pub mod dns_def;
pub mod dns_domain;
pub mod dns_packet;
pub mod dns_question;
pub mod dns_rr;
pub mod dns_type;
pub mod idn_util;
pub mod local_addresses;
pub mod nss_util;
pub mod resolve_hook_util;
pub mod resolve_util;
pub mod resolve_varlink_util;
pub mod resolved_def;
