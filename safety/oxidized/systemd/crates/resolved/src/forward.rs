//! Names that several modules use for types of the libraries.

use std::hash::{Hash, Hasher};
use std::ops::Deref;

use sd_dns::dns_domain::{dns_name_compare_func, dns_name_hash_func};

use crate::manager::Manager;

/// The connection to a client by Varlink, as opposed to a [`Link`](crate::link::Link).
pub type VarlinkLink = sd_daemon_shared::VarlinkLink<Manager>;
pub type BusTrack = sd_daemon_shared::BusTrack<Manager>;
pub type BusMessage = sd_bus::Message;

/// A key with `dns_name_hash_ops`: compared without regard to case and escapes.
#[derive(Clone, Debug)]
pub struct DnsName(pub String);

impl Deref for DnsName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for DnsName {
    fn from(name: &str) -> Self {
        Self(name.into())
    }
}

impl PartialEq for DnsName {
    fn eq(&self, other: &Self) -> bool {
        dns_name_compare_func(self, other).is_eq()
    }
}

impl Eq for DnsName {}

impl Hash for DnsName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        dns_name_hash_func(self, state);
    }
}
