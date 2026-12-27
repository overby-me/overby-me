//! `io.systemd.Metrics`: the states of links, for monitoring.

use std::os::fd::OwnedFd;

use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::argv_util::invoked_by_systemd;
use sd_basic::errno::errno_is_privilege;
use sd_basic::in_addr_util::{in_addr_is_localhost_one, in_addr_prefix_to_string};
use sd_daemon_shared::{AttachedServer, LinkState as VLinkState};
use sd_netlink::linux::IFF_LOOPBACK;
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metrics_method_describe, metrics_method_list,
};
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::json::{Builder, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, SERVER_MODE_MKDIR_0755, ServerFlags};

use crate::networkd_address::address_is_ready;
use crate::networkd_link::link_required_operstate_for_online;
use crate::networkd_link_varlink::VLink;
use crate::networkd_route_util::route_scope_to_string;
use crate::prelude::*;

type Family = MetricFamily<Manager, VLinkState<()>>;

fn link_metric_build_json(
    mf: &Family,
    vl: &VLink,
    m: &Manager,
    extractor: fn(&Link) -> Option<&'static str>,
) -> Result {
    m.links_by_index
        .values()
        .try_for_each(|link| metric_build_send(mf, vl, Some(&link.ifname()), extractor(link), None))
}

fn link_addresses_build_json(mf: &Family, vl: &VLink, m: &mut Manager) -> Result {
    for link in m.links_by_index.values() {
        for a in link.addresses() {
            if !address_is_ready(link, &a) {
                continue;
            }
            if link.flags.get() & IFF_LOOPBACK != 0 && in_addr_is_localhost_one(a.in_addr) {
                continue;
            }
            let fields = Builder::new()
                .string("family", af_to_ipv4_ipv6(a.family))
                .string("scope", &*route_scope_to_string(a.scope.get()));
            let value = in_addr_prefix_to_string(a.in_addr, a.prefixlen.get().into());
            metric_build_send(mf, vl, Some(&link.ifname()), value, Some(fields.build()))?;
        }
    }
    Ok(())
}

fn managed_interfaces_build_json(mf: &Family, vl: &VLink, m: &mut Manager) -> Result {
    let count = m
        .links_by_index
        .values()
        .filter(|link| link.network().is_some())
        .count();
    metric_build_send(mf, vl, None, count as u64, None)
}

fn required_for_online_build_json(mf: &Family, vl: &VLink, m: &mut Manager) -> Result {
    for link in m.links_by_index.values() {
        let Some(network) = link.network() else {
            continue;
        };
        let value = if network.required_for_online == Some(false) {
            "no".to_owned()
        } else {
            let range = link_required_operstate_for_online(link);
            if range.min == range.max {
                range.min.to_string()
            } else {
                format!("{}:{}", range.min, range.max)
            }
        };
        metric_build_send(mf, vl, Some(&link.ifname()), value, None)?;
    }
    Ok(())
}

const fn family(
    name: &'static str,
    description: &'static str,
    type_: MetricFamilyType,
    generate: fn(&Family, &VLink, &mut Manager) -> Result,
) -> Family {
    MetricFamily {
        name,
        description,
        type_,
        generate: Some(generate),
    }
}

/// In alphabetical order.
static NETWORK_METRIC_FAMILY_TABLE: [Family; 9] = [
    family(
        "io.systemd.Network.Address",
        "Per interface metric: configured IP address in CIDR notation",
        MetricFamilyType::String,
        link_addresses_build_json,
    ),
    family(
        "io.systemd.Network.AddressState",
        "Per interface metric: address state",
        MetricFamilyType::String,
        |mf, vl, m| {
            link_metric_build_json(mf, vl, m, |link| Some(link.address_state.get().as_str()))
        },
    ),
    family(
        "io.systemd.Network.AdministrativeState",
        "Per interface metric: administrative state",
        MetricFamilyType::String,
        |mf, vl, m| link_metric_build_json(mf, vl, m, |link| Some(link.state.get().as_str())),
    ),
    family(
        "io.systemd.Network.CarrierState",
        "Per interface metric: carrier state",
        MetricFamilyType::String,
        |mf, vl, m| {
            link_metric_build_json(mf, vl, m, |link| {
                link.carrier_state.get().map(|s| s.as_str())
            })
        },
    ),
    family(
        "io.systemd.Network.IPv4AddressState",
        "Per interface metric: IPv4 address state",
        MetricFamilyType::String,
        |mf, vl, m| {
            link_metric_build_json(mf, vl, m, |link| {
                Some(link.ipv4_address_state.get().as_str())
            })
        },
    ),
    family(
        "io.systemd.Network.IPv6AddressState",
        "Per interface metric: IPv6 address state",
        MetricFamilyType::String,
        |mf, vl, m| {
            link_metric_build_json(mf, vl, m, |link| {
                Some(link.ipv6_address_state.get().as_str())
            })
        },
    ),
    family(
        "io.systemd.Network.ManagedInterfaces",
        "Number of network interfaces managed by systemd-networkd",
        MetricFamilyType::Gauge,
        managed_interfaces_build_json,
    ),
    family(
        "io.systemd.Network.OperationalState",
        "Per interface metric: operational state",
        MetricFamilyType::String,
        |mf, vl, m| link_metric_build_json(mf, vl, m, |link| Some(link.operstate.get().as_str())),
    ),
    family(
        "io.systemd.Network.RequiredForOnline",
        "Per interface metric: required operational state for online, or 'no' if not required",
        MetricFamilyType::String,
        required_for_online_build_json,
    ),
];

fn vl_method_metrics_describe(
    _: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(&NETWORK_METRIC_FAMILY_TABLE, vlink, parameters)
}

fn vl_method_metrics_list(
    m: &mut Manager,
    vlink: &VLink,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_list(&NETWORK_METRIC_FAMILY_TABLE, vlink, parameters, m)
}

/// `metrics_setup_varlink_server()`, without the event loop.
fn metrics_setup_varlink_server() -> Result<sd_daemon_shared::VarlinkServer<Manager>> {
    let s = varlink_server_new(ServerFlags::INHERIT_USERDATA);
    s.add_interface(&VL_INTERFACE_IO_SYSTEMD_METRICS)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to add varlink metrics interface to varlink server"
            )
        })?;
    s.bind_method_many(&[
        ("io.systemd.Metrics.List", vl_method_metrics_list),
        ("io.systemd.Metrics.Describe", vl_method_metrics_describe),
    ])
    .map_err(|e| log_debug_errno!(e, "Failed to register varlink metrics methods"))?;
    s.set_description("varlink-metrics");
    Ok(s)
}

/// `fd` is the socket that the service manager passed, if it did.
pub fn manager_varlink_metrics_init(m: &mut Manager, fd: Option<OwnedFd>) -> Result {
    if m.varlink_metrics_server.is_some() {
        return Ok(());
    }
    if fd.is_none() && invoked_by_systemd() {
        log_debug!(
            "systemd-networkd-varlink-metrics.socket seems to be disabled, not installing metrics varlink server."
        );
        return Ok(());
    }

    let s = metrics_setup_varlink_server()
        .map_err(|e| log_error_errno!(e, "Failed to set up metrics varlink server"))?;
    let r = match fd {
        Some(fd) => s.listen_fd(fd),
        None => match s.listen_address(
            "/run/systemd/report/io.systemd.Network",
            0o666 | SERVER_MODE_MKDIR_0755,
        ) {
            Err(e) if errno_is_privilege(e) => {
                log_warning_errno!(e, "Failed to bind to metrics varlink socket, ignoring");
                return Ok(());
            }
            r => r,
        },
    };
    r.map_err(|e| log_error_errno!(e, "Failed to bind to metrics varlink socket"))?;

    let mut attached = AttachedServer::new(s, sd_event::PRIORITY_NORMAL, None);
    attached
        .watch_sockets(&mut m.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to set up metrics varlink server"))?;
    m.varlink_metrics_server = Some(attached);
    Ok(())
}
