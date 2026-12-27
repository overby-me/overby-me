//! The sysctls of interfaces that .network files set, and noticing when somebody else changes them.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use libsystemd_network::event_util::{
    event_reset_time_relative, event_source_disable, weak_handler,
};
use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::cgroup_util::{cg_path_open, cg_pid_get_path};
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::path_util::path_startswith;
use sd_basic::sd_messages::SD_MESSAGE_SYSCTL_CHANGED;
use sd_basic::socket_address::socket_ipv6_is_supported;
use sd_basic::string_util::enable_disable;
use sd_basic::sysctl_util::{
    SysctlShadow, sysctl_read_ip_property_uint32, sysctl_write_ip_neighbor_property,
    sysctl_write_ip_property, sysctl_write_ip_property_boolean,
};
use sd_basic::time::USEC_PER_MSEC;
use sd_basic::{log_full_errno, log_full_errno_field, log_struct, string_table};
use sd_bpf::bpf_link::bpf_program_attach_cgroup;
use sd_bpf::bpf_program::{
    BPF_MAP_TYPE_RINGBUF, ProgramSpec, bpf_map_new, bpf_map_update_element, bpf_prog_load,
    bpf_program_supported,
};
use sd_bpf::bpf_ringbuf::RingBuffer;
use sd_event::{Enabled, HasEventLoop, SourceId};
use sd_netlink::linux::{ARPHRD_CAN, IFF_LOOPBACK};

use crate::networkd_ipv6ll::link_set_ipv6ll_stable_secret;
use crate::networkd_link::{link_enter_failed, link_ipv6_enabled};
use crate::networkd_lldp_tx::link_lldp_tx_update_capabilities;
use crate::networkd_ndisc::{link_ndisc_enabled, ndisc_flush, ndisc_stop};
use crate::networkd_radv::link_radv_enabled;
use crate::networkd_sysctl_monitor::*;
use crate::networkd_util::AddressFamily;
use crate::prelude::*;

string_table! {
    /// In the order of the kernel's numbers for use_tempaddr.
    pub enum Ipv6PrivacyExtensions {
        No = "no",
        PreferPublic = "prefer-public",
        Yes = "yes",
        /// Leaves it as it is.
        Kernel = "kernel",
    }
}

string_table! {
    /// In the order of the kernel's numbers for rp_filter.
    pub enum IpReversePathFilter {
        No = "no",
        Strict = "strict",
        Loose = "loose",
    }
}

string_table! {
    /// In the order of the kernel's numbers for force_igmp_version.
    pub enum Ipv4ForceIgmpVersion {
        No = "no",
        V1 = "v1",
        V2 = "v2",
        V3 = "v3",
    }
}

/// The BPF program that reports writes to sysctls. It is gone when its link is closed.
pub struct SysctlMonitor {
    source: SourceId,
    written_sysctls: Rc<RingBuffer<OwnedFd>>,
    _link: OwnedFd,
    _cgroup_map: OwnedFd,
}

/// An error ends the monitoring.
fn sysctl_event_handler(shadow: &SysctlShadow, data: &[u8]) -> Result {
    // The messages are checked in upstream's systemd-networkd-tests.py.
    let we = match SysctlWriteEvent::parse(data) {
        Ok(Some(we)) => we,
        Ok(None) => return Ok(()),
        Err(Some(e)) => {
            log_warning_errno!(e, "Sysctl monitor BPF returned error");
            return Ok(());
        }
        Err(None) => {
            log_warning!("Unexpected sysctl event, disabling sysctl monitoring");
            return Err(Errno::EINVAL);
        }
    };

    let path = format!("/proc/sys/{}", we.path);
    // What we never wrote to is up to others.
    let Some(value) = shadow.get(&path).filter(|v| **v != we.newvalue) else {
        return Ok(());
    };
    let comm = if we.comm.is_empty() { "n/a" } else { &we.comm };
    log_struct!(
        LOG_WARNING,
        [
            "MESSAGE_ID" => SD_MESSAGE_SYSCTL_CHANGED,
            "OBJECT_PID" => we.pid,
            "OBJECT_COMM" => comm,
            "SYSCTL" => path,
            "OLDVALUE" => we.current,
            "NEWVALUE" => we.newvalue,
            "OURVALUE" => value,
        ],
        "Foreign process '{comm}[{}]' changed sysctl '{path}' from '{}' to '{}', conflicting with our setting to '{value}'.",
        we.pid,
        we.current,
        we.newvalue
    );
    Ok(())
}

fn on_ringbuf_io(m: &mut Manager) -> Result {
    let Some(ring) = m
        .sysctl_monitor
        .as_ref()
        .map(|s| Rc::clone(&s.written_sysctls))
    else {
        return Ok(());
    };
    if let Err(e) = ring.consume(|data| sysctl_event_handler(&m.sysctl_shadow, data)) {
        log_error_errno!(e, "Error polling ring buffer");
    }
    Ok(())
}

pub fn manager_install_sysctl_monitor(m: &mut Manager) -> Result {
    if let Err(e) = bpf_program_supported() {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "sysctl monitor disabled, as BPF support is not available."
        );
        return Ok(());
    }
    let cgroup = cg_pid_get_path(0)
        .map_err(|e| log_warning_errno!(e, "Failed to get cgroup path, ignoring"))?;
    let root =
        cg_path_open("/").map_err(|e| log_warning_errno!(e, "Failed to open cgroup, ignoring"))?;

    let load = || -> Result<(OwnedFd, OwnedFd, OwnedFd)> {
        let cgroup_map = bpf_map_new("cgroup_map", BPF_MAP_TYPE_CGROUP_ARRAY, 4, 4, 1, 0)?;
        let written_sysctls =
            bpf_map_new("written_sysctls", BPF_MAP_TYPE_RINGBUF, 0, 0, 256 * 1024, 0)?;
        let spec = ProgramSpec {
            prog_type: BPF_PROG_TYPE_CGROUP_SYSCTL,
            name: "sysctl_monitor",
            expected_attach_type: BPF_CGROUP_SYSCTL,
            ..Default::default()
        };
        let prog = bpf_prog_load(
            &spec,
            &sysctl_monitor_program(cgroup_map.as_fd(), written_sysctls.as_fd()),
        )?;
        Ok((cgroup_map, written_sysctls, prog))
    };
    let (cgroup_map, written_sysctls, prog) = load().map_err(|e| {
        let level = if e == Errno::EINVAL {
            LOG_DEBUG
        } else {
            LOG_INFO
        };
        log_full_errno!(
            level,
            e,
            "Unable to load sysctl monitor BPF program, ignoring"
        )
    })?;

    let cgroup_fd =
        cg_path_open(&cgroup).map_err(|e| log_warning_errno!(e, "Failed to open cgroup"))?;
    bpf_map_update_element(cgroup_map.as_fd(), &0u32, &cgroup_fd.as_raw_fd())
        .map_err(|e| log_warning_errno!(e, "Failed to update cgroup map"))?;
    let link =
        bpf_program_attach_cgroup(prog.as_fd(), root.as_fd(), BPF_CGROUP_SYSCTL).map_err(|e| {
            log_warning_errno!(
                e,
                "Unable to attach sysctl monitor BPF program to cgroup, ignoring"
            )
        })?;

    let ring = RingBuffer::new(written_sysctls)
        .map_err(|e| log_warning_errno!(e, "Failed to create ring buffer"))?;
    let source = m
        .event_loop()
        .add_io(
            ring.epoll_fd().as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|m, _, _| on_ringbuf_io(m)),
        )
        .map_err(|e| log_warning_errno!(e, "Failed to watch sysctl event ringbuffer"))?;
    m.sysctl_monitor = Some(SysctlMonitor {
        source,
        written_sysctls: Rc::new(ring),
        _link: link,
        _cgroup_map: cgroup_map,
    });
    Ok(())
}

pub fn manager_remove_sysctl_monitor(m: &mut Manager) {
    if let Some(monitor) = m.sysctl_monitor.take() {
        m.event_loop().remove(monitor.source);
    }
    m.sysctl_shadow.clear();
}

pub fn link_clear_sysctl_shadows(m: &mut Manager, link: &Link) {
    let ifname = link.ifname();
    let own = ["ipv4", "ipv6"].map(|family| format!("/proc/sys/net/{family}/conf/{ifname}"));
    m.sysctl_shadow.retain(|key, _| {
        own.iter()
            .all(|prefix| path_startswith(key, prefix).is_none())
    });
}

/// `sysctl_write_ip_property_tristate()`: leaves it alone if there is no value.
fn write_tristate(
    m: &mut Manager,
    af: i32,
    ifname: &str,
    property: &str,
    value: Option<bool>,
) -> Result {
    let Some(value) = value else { return Ok(()) };
    sysctl_write_ip_property_boolean(
        af,
        Some(ifname),
        property,
        value,
        Some(&mut m.sysctl_shadow),
    )
}

/// `sysctl_write_ip_property_int()` and `..._uint32()`
fn write_number(
    m: &mut Manager,
    af: i32,
    ifname: &str,
    property: &str,
    value: &impl ToString,
) -> Result {
    sysctl_write_ip_property(
        af,
        Some(ifname),
        property,
        &value.to_string(),
        Some(&mut m.sysctl_shadow),
    )
}

/// The place in `ip_forwarding`.
fn family_index(family: i32) -> usize {
    usize::from(family == AF_INET6)
}

fn family_name(family: i32) -> &'static str {
    af_to_ipv4_ipv6(family).unwrap_or_default()
}

fn manager_set_ip_forwarding(m: &mut Manager, family: i32) {
    if family == AF_INET6 && !socket_ipv6_is_supported() {
        return;
    }
    let t = m.ip_forwarding[family_index(family)];
    let (verb, name) = (enable_disable(t != Some(false)), family_name(family));

    if let Err(e) = write_tristate(m, family, "default", "forwarding", t) {
        log_warning_errno!(e, "Failed to {verb} the default {name} forwarding");
    }
    if let Err(e) = write_tristate(m, family, "all", "forwarding", t) {
        log_warning_errno!(e, "Failed to {verb} {name} forwarding for all interfaces");
    }
}

pub fn manager_set_sysctl(m: &mut Manager) {
    manager_set_ip_forwarding(m, AF_INET);
    manager_set_ip_forwarding(m, AF_INET6);
}

/// The .network file, if there is one and the interface can have sysctls of the family.
fn configured_for_family(link: &Link, family: i32) -> Option<Rc<Network>> {
    let network = link.network()?;
    if link.flags.get() & IFF_LOOPBACK != 0 {
        return None;
    }
    // CAN devices know nothing about IP. link_set_ipv6_mtu() may be called for them nevertheless.
    if link.iftype == ARPHRD_CAN || (family == AF_INET6 && !socket_ipv6_is_supported()) {
        return None;
    }
    Some(network)
}

fn link_update_ipv6_sysctl(m: &mut Manager, link: &Rc<Link>) -> Result {
    if configured_for_family(link, AF_INET6).is_none() || !link_ipv6_enabled(link) {
        return Ok(());
    }
    write_tristate(m, AF_INET6, &link.ifname(), "disable_ipv6", Some(false))
}

pub fn link_get_ip_forwarding(m: &Manager, link: &Link, family: i32) -> Option<bool> {
    let network = link.network()?;
    if let Some(b) = network.ip_forwarding[family_index(family)] {
        return Some(b);
    }
    if network
        .ip_masquerade
        .contains(AddressFamily::from_af(family))
        || (family == AF_INET6 && link_radv_enabled(link))
    {
        return Some(true);
    }
    m.ip_forwarding[family_index(family)]
}

fn link_set_ip_forwarding_impl(m: &mut Manager, link: &Rc<Link>, family: i32) -> Result {
    if configured_for_family(link, family).is_none() {
        return Ok(());
    }
    let t = link_get_ip_forwarding(m, link, family);
    write_tristate(m, family, &link.ifname(), "forwarding", t).map_err(|e| {
        let verb = enable_disable(t != Some(false));
        log_link_warning_errno!(
            link,
            e,
            "Failed to {verb} {} forwarding, ignoring",
            family_name(family)
        )
    })
}

fn link_reapply_ip_forwarding(m: &mut Manager, link: &Rc<Link>, family: i32) -> Result {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }
    let _ = link_set_ip_forwarding_impl(m, link, family);

    let mut ret = link_lldp_tx_update_capabilities(m, link).map_err(|e| {
        log_link_warning_errno!(link, e, "Could not update LLDP capabilities, ignoring")
    });
    if family == AF_INET6 && !link_ndisc_enabled(m, link) {
        let r = ndisc_stop(m, link).map_err(|e| {
            log_link_warning_errno!(link, e, "Could not stop IPv6 Router Discovery, ignoring")
        });
        ret = ret.and(r);
        ndisc_flush(m, link);
    }
    ret
}

fn link_set_ip_forwarding(m: &mut Manager, link: &Rc<Link>, family: i32) -> Result {
    let Some(network) = configured_for_family(link, family) else {
        return Ok(());
    };

    // Masquerading does not work without the global setting, so unless somebody said something about that, it is changed, too.
    let global = m.ip_forwarding[family_index(family)];
    if !network
        .ip_masquerade
        .contains(AddressFamily::from_af(family))
        || global.is_some()
    {
        return link_set_ip_forwarding_impl(m, link, family);
    }
    log_link_notice!(
        link,
        "IPMasquerade= is enabled on the interface, enabling the global IPv6Forwarding= setting, which may affect NDisc \
         and DHCPv6 client on other interfaces."
    );
    m.ip_forwarding[family_index(family)] = Some(true);
    manager_set_ip_forwarding(m, family);
    for other in m.links() {
        if link_reapply_ip_forwarding(m, &other, family).is_err() {
            link_enter_failed(m, &other);
        }
    }
    Ok(())
}

pub fn link_set_ipv6_mtu(m: &mut Manager, link: &Rc<Link>, log_level: i32) -> Result {
    let Some(network) = configured_for_family(link, AF_INET6) else {
        return Ok(());
    };
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }
    let waiting = link.ipv6_mtu_wait_synced_event_source.get();
    if waiting.is_some_and(|s| m.event_loop().enabled(s) != Enabled::Off) {
        log_link_debug!(
            link,
            "Waiting for IPv6 MTU is synced to link MTU, delaying to set IPv6 MTU."
        );
        return Ok(());
    }

    let from_router = if network.ndisc_use_mtu {
        link.ndisc_mtu.get()
    } else {
        0
    };
    let mut mtu = if from_router == 0 {
        network.ipv6_mtu
    } else {
        from_router
    };
    if mtu == 0 {
        return Ok(());
    }
    let max = link.mtu.get();
    if mtu > max {
        log_link_full!(
            link,
            log_level,
            "Reducing requested IPv6 MTU {mtu} to the interface's maximum MTU {max}."
        );
        mtu = max;
    }
    write_number(m, AF_INET6, &link.ifname(), "mtu", &mtu)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to set IPv6 MTU to {mtu}"))
}

fn is_ipv6_mtu_synced(link: &Link) -> Result<bool> {
    sysctl_read_ip_property_uint32(AF_INET6, Some(&link.ifname()), "mtu")
        .map(|mtu| mtu == link.mtu.get())
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to read IPv6 MTU"))
}

/// The kernel sets the MTU for IPv6 to that of the device a moment after the latter was changed. Ours has to come later.
fn link_set_ipv6_mtu_async_impl(m: &mut Manager, link: &Rc<Link>) -> Result {
    let trials = link.ipv6_mtu_wait_trial_count.get() + 1;
    link.ipv6_mtu_wait_trial_count.set(trials);
    if trials >= 10 {
        log_link_debug!(
            link,
            "Timed out waiting for IPv6 MTU being synced to link MTU, proceeding anyway."
        );
        return link_set_ipv6_mtu(m, link, LOG_INFO);
    }
    if is_ipv6_mtu_synced(link)? {
        return link_set_ipv6_mtu(m, link, LOG_INFO);
    }

    event_reset_time_relative(
        m.event_loop(),
        &link.ipv6_mtu_wait_synced_event_source,
        libc::CLOCK_BOOTTIME,
        100 * USEC_PER_MSEC,
        0,
        weak_handler(link, |link, m| {
            let _ = link_set_ipv6_mtu_async_impl(m, link);
            Ok(())
        }),
        0,
        "ipv6-mtu-wait-synced",
    )
    .map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to configure timer event source for waiting for IPv6 MTU being synced"
        )
    })?;

    // It may have happened just now.
    if is_ipv6_mtu_synced(link)? {
        event_source_disable(m.event_loop(), &link.ipv6_mtu_wait_synced_event_source);
        return link_set_ipv6_mtu(m, link, LOG_INFO);
    }
    log_link_debug!(
        link,
        "IPv6 MTU is not synced to the link MTU after it is changed. Waiting for a while."
    );
    Ok(())
}

pub fn link_set_ipv6_mtu_async(m: &mut Manager, link: &Rc<Link>) -> Result {
    link.ipv6_mtu_wait_trial_count.set(0);
    link_set_ipv6_mtu_async_impl(m, link)
}

fn link_set_ipv6_privacy_extensions(m: &mut Manager, network: &Network, ifname: &str) -> Result {
    match network
        .ipv6_privacy_extensions
        .unwrap_or(m.ipv6_privacy_extensions)
    {
        Ipv6PrivacyExtensions::Kernel => Ok(()),
        val => write_number(m, AF_INET6, ifname, "use_tempaddr", &(val as u8)),
    }
}

fn link_set_ipv6_retransmission_time(m: &mut Manager, network: &Network, ifname: &str) -> Result {
    let usec = network.ipv6_retransmission_time;
    let ms = usec.div_ceil(USEC_PER_MSEC);
    if usec == 0 || usec == USEC_INFINITY || ms > Usec::from(u32::MAX) {
        return Ok(());
    }
    let shadow = Some(&mut m.sysctl_shadow);
    sysctl_write_ip_neighbor_property(
        AF_INET6,
        Some(ifname),
        "retrans_time_ms",
        &ms.to_string(),
        shadow,
    )
}

pub fn link_set_sysctl(m: &mut Manager, link: &Rc<Link>) -> Result {
    let warn = |r: Result, what: &str| {
        if let Err(e) = r {
            log_link_warning_errno!(link, e, "Cannot {what}");
        }
    };
    let name = link.ifname();
    let ifname = &*name;

    warn(link_update_ipv6_sysctl(m, link), "enable IPv6, ignoring");

    let ipv4 = configured_for_family(link, AF_INET);
    let ipv6 = configured_for_family(link, AF_INET6);
    if let Some(n) = &ipv4 {
        warn(
            write_tristate(m, AF_INET, ifname, "proxy_arp", n.proxy_arp),
            "configure proxy ARP for interface, ignoring",
        );
        warn(
            write_tristate(m, AF_INET, ifname, "proxy_arp_pvlan", n.proxy_arp_pvlan),
            "configure proxy ARP private VLAN for interface, ignoring",
        );
    }

    let _ = link_set_ip_forwarding(m, link, AF_INET);
    let _ = link_set_ip_forwarding(m, link, AF_INET6);

    if let Some(n) = &ipv6 {
        warn(
            link_set_ipv6_privacy_extensions(m, n, ifname),
            "configure IPv6 privacy extensions for interface, ignoring",
        );
        warn(
            write_number(m, AF_INET6, ifname, "accept_ra", &0),
            "disable kernel IPv6 accept_ra for interface, ignoring",
        );
        if let Some(transmits) = n.ipv6_dad_transmits {
            warn(
                write_number(m, AF_INET6, ifname, "dad_transmits", &transmits),
                "set IPv6 dad transmits for interface, ignoring",
            );
        }
        if n.ipv6_hop_limit > 0 {
            warn(
                write_number(m, AF_INET6, ifname, "hop_limit", &n.ipv6_hop_limit),
                "set IPv6 hop limit for interface, ignoring",
            );
        }
        warn(
            link_set_ipv6_retransmission_time(m, n, ifname),
            "set IPv6 retransmission time for interface, ignoring",
        );
        warn(
            write_tristate(m, AF_INET6, ifname, "proxy_ndp", n.ipv6_proxy_ndp),
            "set IPv6 proxy NDP, ignoring",
        );
    }

    let _ = link_set_ipv6_mtu(m, link, LOG_INFO);
    warn(
        link_set_ipv6ll_stable_secret(m, link),
        "set stable secret address for IPv6 link-local address",
    );

    if let Some(n) = &ipv4 {
        for (property, value) in [
            ("accept_local", n.ipv4_accept_local),
            ("route_localnet", n.ipv4_route_localnet),
            ("src_valid_mark", n.ipv4_src_valid_mark),
        ] {
            let what = format!("set IPv4 {property} flag for interface, ignoring");
            warn(write_tristate(m, AF_INET, ifname, property, value), &what);
        }
        if let Some(v) = n.ipv4_rp_filter {
            warn(
                write_number(m, AF_INET, ifname, "rp_filter", &(v as u8)),
                "set IPv4 reverse path filtering for interface, ignoring",
            );
        }
        if let Some(v) = n.ipv4_force_igmp_version {
            warn(
                write_number(m, AF_INET, ifname, "force_igmp_version", &(v as u8)),
                "set IPv4 force igmp version, ignoring",
            );
        }
        // Otherwise the kernel removes the new address of a DHCP lease, which is a secondary one, together with the old one when
        // that expires. https://github.com/systemd/systemd/issues/7163
        warn(
            write_tristate(m, AF_INET, ifname, "promote_secondaries", Some(true)),
            "enable promote_secondaries for interface, ignoring",
        );
        // The conditions are the same.
        warn(
            write_tristate(m, libc::AF_MPLS, ifname, "input", n.mpls_input),
            "set MPLS input, ignoring",
        );
    }
    Ok(())
}

pub fn config_parse_ipv6_privacy_extensions<T: From<Ipv6PrivacyExtensions>>(
    c: &ParseContext<'_>,
    data: &mut T,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        Ipv6PrivacyExtensions::from_string_with_boolean(s, Ipv6PrivacyExtensions::Yes).map(T::from)
    })
}

pub fn config_parse_ip_reverse_path_filter(
    c: &ParseContext<'_>,
    data: &mut Option<IpReversePathFilter>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| IpReversePathFilter::from_string(s).map(Some))
}

pub fn config_parse_ipv4_force_igmp_version(
    c: &ParseContext<'_>,
    data: &mut Option<Ipv4ForceIgmpVersion>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| Ipv4ForceIgmpVersion::from_string(s).map(Some))
}

pub fn config_parse_ip_forward_deprecated<T>(c: &ParseContext<'_>, _: &mut T) -> Result<bool> {
    conf_log!(
        c,
        LOG_WARNING,
        "IPForward= setting is deprecated. Please use IPv4Forwarding= and/or IPv6Forwarding= in networkd.conf for global \
         setting, and the same settings in .network files for per-interface setting."
    );
    Ok(false)
}
