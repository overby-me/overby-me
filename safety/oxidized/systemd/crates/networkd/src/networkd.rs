//! The daemon that configures network interfaces after .netdev and .network files.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libmount.so.1", "libselinux.so.1";
    suggested: "libidn2.so.0";
}

#[macro_use]
mod log_macros;

mod conf_parser;
mod forward;
mod netdev;
mod networkd_address;
mod networkd_address_generation;
mod networkd_address_label;
mod networkd_address_pool;
mod networkd_bridge_fdb;
mod networkd_bridge_mdb;
mod networkd_bridge_vlan;
mod networkd_can;
mod networkd_conf;
mod networkd_dhcp4;
mod networkd_dhcp4_bus;
mod networkd_dhcp6;
mod networkd_dhcp6_bus;
mod networkd_dhcp_common;
mod networkd_dhcp_prefix_delegation;
mod networkd_dhcp_relay;
mod networkd_dhcp_server;
mod networkd_dhcp_server_bus;
mod networkd_dhcp_server_static_lease;
mod networkd_dns;
mod networkd_ipv4acd;
mod networkd_ipv4ll;
mod networkd_ipv6ll;
mod networkd_json;
mod networkd_link;
mod networkd_link_bus;
mod networkd_link_varlink;
mod networkd_lldp_rx;
mod networkd_lldp_tx;
mod networkd_manager;
mod networkd_manager_bus;
mod networkd_manager_varlink;
mod networkd_ndisc;
mod networkd_neighbor;
mod networkd_neighbor_proxy;
mod networkd_netlabel;
mod networkd_network;
mod networkd_network_bus;
mod networkd_network_gperf;
mod networkd_nexthop;
mod networkd_ntp;
mod networkd_queue;
mod networkd_radv;
mod networkd_resolve_hook;
mod networkd_route;
mod networkd_route_metric;
mod networkd_route_nexthop;
mod networkd_route_util;
mod networkd_routing_policy_rule;
mod networkd_serialize;
mod networkd_setlink;
mod networkd_speed_meter;
mod networkd_sriov;
mod networkd_state_file;
mod networkd_sysctl;
mod networkd_sysctl_monitor;
mod networkd_util;
mod networkd_varlink_metrics;
mod networkd_wifi;
mod networkd_wiphy;
mod networkd_wwan;
mod networkd_wwan_bus;
mod prelude;
mod resolve_hook_util;
mod resolve_util;
mod tc;
#[cfg(test)]
#[path = "tests/util.rs"]
mod test_util;
mod wifi_util;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::capability_util::{
    CAP_BPF, CAP_NET_ADMIN, CAP_NET_BIND_SERVICE, CAP_NET_BROADCAST, CAP_NET_RAW, CAP_SYS_ADMIN,
    drop_privileges,
};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::mkdir::{MkdirFlags, mkdir_safe_label};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, UserCredsFlags, get_user_creds_ids};
use sd_basic::{Result, log_error_errno, log_warning_errno};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_net_shared::vlan_util;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};

use crate::networkd_conf::manager_parse_config_file;
use crate::networkd_manager::{
    BUS_OBJECTS, Manager, manager_enumerate, manager_free, manager_load_config, manager_new,
    manager_setup, manager_start,
};
use crate::networkd_serialize::manager_deserialize;

const USER: &str = "systemd-network";

static ITEMS: &[Item<()>] = &[service_command(
    &["systemd-networkd"],
    "Manage and configure network devices, create virtual network devices.",
    &["systemd-networkd.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);

/// If we are not root, somebody else has done this for us.
fn become_network_user() -> Result {
    let (_, uid, gid) = get_user_creds_ids(USER, UserCredsFlags::empty())
        .map_err(|e| log_error_errno!(e, "Cannot resolve user name {USER}"))?;

    // The unit has RuntimeDirectory= for this.
    if let Err(e) = mkdir_safe_label("/run/systemd/netif", 0o755, uid, gid, MkdirFlags::WARN_MODE) {
        log_warning_errno!(e, "Could not create runtime directory");
    }

    let keep = [
        CAP_NET_ADMIN,
        CAP_NET_BIND_SERVICE,
        CAP_NET_BROADCAST,
        CAP_NET_RAW,
        CAP_SYS_ADMIN,
        CAP_BPF,
    ];
    drop_privileges(uid, gid, keep.iter().fold(0, |all, c| all | 1u64 << c))
        .map_err(|e| log_error_errno!(e, "Failed to drop privileges"))
}

fn manager_run(m: &mut Manager) -> Result<i32> {
    manager_setup(m).map_err(|e| log_error_errno!(e, "Could not set up manager"))?;
    if let Err(e) = manager_parse_config_file(m) {
        log_warning_errno!(e, "Failed to parse configuration file");
    }
    manager_load_config(m)
        .map_err(|e| log_error_errno!(e, "Could not load configuration files"))?;
    manager_enumerate(m)?;
    if let Err(e) = manager_deserialize(m) {
        log_warning_errno!(e, "Failed to deserialize the previous invocation, ignoring");
    }
    manager_start(m).map_err(|e| log_error_errno!(e, "Could not start manager"))?;

    let _stopping = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    event_loop(m).map_err(|e| log_error_errno!(e, "Event loop failed"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };
    if nix::unistd::geteuid().is_root() {
        become_network_user()?;
    }

    // These have to belong to our user, and others wait for them with inotify.
    for path in [
        "/run/systemd/netif/dhcp-server-lease/",
        "/run/systemd/netif/leases/",
        "/run/systemd/netif/links/",
    ] {
        if let Err(e) =
            mkdir_safe_label(path, 0o755, UID_INVALID, GID_INVALID, MkdirFlags::WARN_MODE)
        {
            log_warning_errno!(e, "Could not create directory '{path}'");
        }
    }

    let mut m = manager_new(false).map_err(|e| log_error_errno!(e, "Could not create manager"))?;
    let r = manager_run(&mut m);
    manager_free(&mut m);
    r
}

fn main() -> ExitCode {
    main_function(run)
}
