//! `io.systemd.Network`: the Varlink interface of the daemon as a whole.

use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::fstat;
use sd_basic::fd_util::fd_verify_safe_flags_full;
use sd_basic::socket_netlink::netns_get_nsid;
use sd_basic::stat_util::{fd_is_read_only_fs, stat_inode_same, stat_verify_directory};
use sd_basic::{log_full_errno, log_warning_errno_field};
use sd_daemon_shared::bus_polkit::varlink_dispatch_polkit_only;
use sd_daemon_shared::{AttachedServer, LinkState};
use sd_varlink::interfaces::varlink_io_systemd_network::VL_INTERFACE_IO_SYSTEMD_NETWORK;
use sd_varlink::interfaces::varlink_io_systemd_network_link::VL_INTERFACE_IO_SYSTEMD_NETWORK_LINK;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::json::{self, Builder, DispatchField, NULLABLE, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, MethodFn, ServerFlags, dispatch_table};

use crate::networkd_dhcp_server::manager_toggle_dhcp4_server_state;
use crate::networkd_json::manager_build_json;
use crate::networkd_link_varlink::*;
use crate::networkd_manager::manager_reload;
use crate::networkd_manager_bus::network_namespace_inode;
use crate::prelude::*;

const SOCKET_PATH: &str = "/run/systemd/netif/io.systemd.Network";

fn vl_method_describe(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vlink.dispatch_empty(parameters)?;
    vlink.reply(
        manager_build_json(m).map_err(|e| log_error_errno!(e, "Failed to format JSON data"))?,
    )
}

fn vl_method_get_states(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vlink.dispatch_empty(parameters)?;
    vlink.reply(
        Builder::new()
            .enumeration("AddressState", m.address_state.as_str())
            .enumeration("IPv4AddressState", m.ipv4_address_state.as_str())
            .enumeration("IPv6AddressState", m.ipv6_address_state.as_str())
            .string("CarrierState", m.carrier_state.map(|s| s.as_str()))
            .enumeration_non_empty("OnlineState", m.online_state.map(|s| s.as_str()))
            .string("OperationalState", m.operational_state.as_str()),
    )
}

fn vl_method_get_namespace_id(
    _: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vlink.dispatch_empty(parameters)?;

    // Every namespace has an inode number. The nsid exists only for network namespaces, and not before it is assigned.
    let nsid = netns_get_nsid(None).inspect_err(|e| {
        let level = if *e == Errno::ENODATA {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, *e, "Failed to query network nsid, ignoring");
    });
    vlink.reply(
        Builder::new()
            .unsigned("NamespaceId", network_namespace_inode())
            .pair("NamespaceNSID", nsid.ok().filter(|nsid| *nsid != u32::MAX)),
    )
}

/// An array.
fn lldp_neighbors(link: &Link) -> Value {
    link.lldp_rx
        .borrow()
        .as_ref()
        .map_or(json::json!([]), |lldp_rx| lldp_rx.build_neighbors_json())
}

fn link_append_lldp_neighbors(link: &Link, v: Value, array: &mut Vec<Value>) {
    let neighbors = Builder::new()
        .integer("InterfaceIndex", link.ifindex)
        .string("InterfaceName", &*link.ifname())
        .strv_non_empty(
            "InterfaceAlternativeNames",
            link.alternative_names.borrow().iter(),
        )
        .pair("Neighbors", v);
    array.push(neighbors.build());
}

fn vl_method_get_lldp_neighbors(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut array = Vec::new();
    if let Some(link) = dispatch_link(vlink, parameters, m, false)? {
        link_append_lldp_neighbors(&link, lldp_neighbors(&link), &mut array);
    } else {
        for link in m.links_by_index.values() {
            let v = lldp_neighbors(link);
            if v.as_array().is_some_and(|v| !v.is_empty()) {
                link_append_lldp_neighbors(link, v, &mut array);
            }
        }
    }
    vlink.reply(Builder::new().pair("Neighbors", array))
}

/// Whether the directory that came with the call is another one than we have. The client was told if it is on a read-only file system.
fn check_persistent_storage(m: &Manager, vlink: &VLink) -> Result<bool> {
    let fd = vlink.peek_dup_fd(0).map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to peek file descriptor of the persistent storage"
        )
    })?;
    fd_verify_safe_flags_full(fd.as_fd(), OFlag::O_DIRECTORY).map_err(|e| {
        if e == Errno::EREMOTEIO {
            log_warning_errno_field!(
                Errno::EREMOTEIO,
                "Passed persistent storage fd has unexpected flags, refusing."
            );
            return e;
        }
        log_warning_errno!(e, "Failed to verify flags of passed persistent storage fd")
    })?;

    let read_only = fd_is_read_only_fs(fd.as_fd()).map_err(|e| {
        log_warning_errno!(e, "Failed to check if the persistent storage is writable")
    })?;
    if read_only {
        log_warning!("The persistent storage is on read-only filesystem.");
        return vlink
            .error("io.systemd.Network.StorageReadOnly", ())
            .map(|()| false);
    }

    let st = fstat(&fd)
        .map_err(|e| log_warning_errno!(e, "Failed to stat the passed persistent storage fd"))?;
    stat_verify_directory(&st).map_err(|e| {
        log_warning_errno!(
            e,
            "The passed persistent storage fd is not a directory, refusing"
        )
    })?;

    let previous = m
        .persistent_storage_fd
        .as_ref()
        .and_then(|fd| fstat(fd).ok());
    Ok(!previous.is_some_and(|previous| stat_inode_same(&st, &previous)))
}

fn vl_method_set_persistent_storage(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        ready: bool,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "Ready", VariantType::Boolean, json::dispatch_bool, ready, 0;
    };
    let mut p = Parameters::default();
    vlink.dispatch(parameters, TABLE, &mut p)?;

    let changes = if p.ready {
        check_persistent_storage(m, vlink)?
    } else {
        m.persistent_storage_fd.is_some()
    };
    if !changes {
        return vlink.reply(());
    }
    if !verify_polkit(
        m,
        vlink,
        "org.freedesktop.network1.set-persistent-storage",
        &[],
    )? {
        return Ok(());
    }

    m.persistent_storage_fd = if p.ready {
        let fd = vlink.take_fd(0).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to take file descriptor of the persistent storage"
            )
        })?;
        Some(fd)
    } else {
        None
    };
    manager_toggle_dhcp4_server_state(m, p.ready);
    vlink.reply(())
}

/// Of two interfaces. Only ours can do without reconfiguring the links.
fn vl_method_reload(m: &mut Manager, vlink: &VLink, parameters: &Value, _: MethodFlags) -> Result {
    #[derive(Default)]
    struct Parameters {
        reconfigure_links: Option<bool>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "reconfigureLinks", VariantType::Boolean, json::dispatch_tristate, reconfigure_links, NULLABLE;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    if m.reloading.get() > 0 {
        return vlink.error("io.systemd.Network.AlreadyReloading", ());
    }
    let mut p = Parameters::default();
    if vlink.current_method()? == "io.systemd.Network.Reload" {
        vlink.dispatch(parameters, TABLE, &mut p)?;
    } else {
        varlink_dispatch_polkit_only(vlink, parameters)?;
    }
    if !verify_polkit(m, vlink, "org.freedesktop.network1.reload", &[])? {
        return Ok(());
    }

    manager_reload(
        m,
        Some(&varlink_reload_reply(vlink)),
        p.reconfigure_links != Some(false),
    )
    .map_err(|e| log_error_errno!(e, "Failed to reload"))?;
    if m.reloading.get() > 0 {
        return Ok(()); // The reply comes later.
    }
    vlink.reply(())
}

const METHODS: &[(&str, MethodFn<Manager, LinkState<()>>)] = &[
    ("io.systemd.Network.Describe", vl_method_describe),
    ("io.systemd.Network.GetStates", vl_method_get_states),
    (
        "io.systemd.Network.GetNamespaceId",
        vl_method_get_namespace_id,
    ),
    (
        "io.systemd.Network.GetLLDPNeighbors",
        vl_method_get_lldp_neighbors,
    ),
    ("io.systemd.Network.Reload", vl_method_reload),
    (
        "io.systemd.Network.SetPersistentStorage",
        vl_method_set_persistent_storage,
    ),
    ("io.systemd.Network.Link.Describe", vl_method_link_describe),
    ("io.systemd.Network.Link.Up", vl_method_link_up),
    ("io.systemd.Network.Link.Down", vl_method_link_down),
    ("io.systemd.Network.Link.Renew", vl_method_link_renew),
    (
        "io.systemd.Network.Link.ForceRenew",
        vl_method_link_force_renew,
    ),
    (
        "io.systemd.Network.Link.Reconfigure",
        vl_method_link_reconfigure,
    ),
    ("io.systemd.service.Ping", varlink_method_ping),
    ("io.systemd.service.Reload", vl_method_reload),
    (
        "io.systemd.service.SetLogLevel",
        varlink_method_set_log_level,
    ),
    (
        "io.systemd.service.GetLogLevel",
        varlink_method_get_log_level,
    ),
    (
        "io.systemd.service.GetEnvironment",
        varlink_method_get_environment,
    ),
];

/// `fd` is the socket that the service manager passed, if it did.
pub fn manager_varlink_init(m: &mut Manager, fd: Option<OwnedFd>) -> Result {
    if m.varlink_server.is_some() {
        return Ok(());
    }

    let flags = ServerFlags::ACCOUNT_UID
        | ServerFlags::INHERIT_USERDATA
        | ServerFlags::ALLOW_FD_PASSING_INPUT;
    let s = varlink_server_new(flags);
    s.set_description("varlink-api-network");
    s.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_NETWORK,
        &VL_INTERFACE_IO_SYSTEMD_NETWORK_LINK,
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
    ])
    .map_err(|e| log_error_errno!(e, "Failed to add Network interface to varlink server"))?;
    s.bind_method_many(METHODS)
        .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;

    fd.map_or_else(
        || s.listen_address(SOCKET_PATH, 0o666),
        |fd| s.listen_fd(fd),
    )
    .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket '{SOCKET_PATH}'"))?;

    let mut attached = AttachedServer::new(s, sd_event::PRIORITY_NORMAL, None);
    attached
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    m.varlink_server = Some(attached);
    Ok(())
}

#[cfg(test)]
#[path = "tests/networkd_manager_varlink.rs"]
mod tests;
