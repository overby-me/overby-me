//! `src/timesync/timesyncd-server.c`: the servers we know of, and their addresses.

use sd_basic::socket_address::{Sockaddr, sockaddr_pretty};
use sd_basic::{log_debug, string_table};

use crate::timesyncd_manager::{
    Manager, bus_manager_emit_ntp_server_changed, manager_set_server_address,
    manager_set_server_name,
};

string_table! {
    pub enum ServerType {
        System = "system",
        Fallback = "fallback",
        Link = "link",
        Runtime = "runtime",
    }
}

pub struct ServerName {
    pub id: u64,
    pub string: String,
    pub addresses: Vec<Sockaddr>,
}

/// A server for as long as it is in its list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerId {
    pub type_: ServerType,
    pub id: u64,
}

/// `server_address_pretty()`
pub fn server_address_pretty(a: &Sockaddr) -> String {
    sockaddr_pretty(a, true, true).unwrap_or_else(|_| "n/a".into())
}

pub fn server_name_new(m: &mut Manager, type_: ServerType, string: &str) {
    m.last_server_id += 1;
    m.servers[type_ as usize].push(ServerName {
        id: m.last_server_id,
        string: string.into(),
        addresses: Vec::new(),
    });
    bus_manager_emit_ntp_server_changed(m, type_);

    // The fallback servers are only for when there are no others.
    if type_ != ServerType::Fallback
        && m.current_server_name
            .is_some_and(|n| n.type_ == ServerType::Fallback)
    {
        manager_set_server_name(m, None);
    }
    log_debug!("Added new {type_} server {string}.");
}

pub fn server_name_free(m: &mut Manager, n: ServerId) {
    server_name_flush_addresses(m, n);
    let list = &mut m.servers[n.type_ as usize];
    let Some(name) = list
        .iter()
        .position(|s| s.id == n.id)
        .map(|i| list.remove(i))
    else {
        return;
    };
    bus_manager_emit_ntp_server_changed(m, n.type_);
    if m.current_server_name == Some(n) {
        manager_set_server_name(m, None);
    }
    log_debug!("Removed server {}.", name.string);
}

pub fn server_name_flush_addresses(m: &mut Manager, n: ServerId) {
    let Some(name) = m.server_mut(n) else { return };
    name.addresses.clear();
    if m.current_server_name == Some(n) {
        manager_set_server_address(m, None);
    }
}
