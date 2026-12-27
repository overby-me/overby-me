use std::os::fd::{AsFd, AsRawFd};
use std::rc::Rc;

use indexmap::IndexMap;
use libsystemd_network::dns_configuration::DnsConfiguration;
use libsystemd_network::network_util::{
    AddressFamily, LinkAddressState, LinkOperationalState, LinkOperationalStateRange,
};
use libsystemd_network::sd_network::NetworkMonitor;
use sd_basic::string_util::strna;
use sd_basic::strv::strv_fnmatch;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning, log_warning_errno};
use sd_daemon_shared::application;
use sd_daemon_shared::daemon::{Daemon, set_signal_exit};
use sd_daemon_shared::varlink_event::AttachedClient;
use sd_net_shared::log_link_debug;
use sd_netlink::netlink_types_rtnl::{RTM_DELLINK, RTM_GETLINK, RTM_NEWLINK};
use sd_netlink::{EventNetlink, MatchHandler, Message, Netlink};
use sd_varlink::json::{Builder, Value};
use sd_varlink::{ERROR_DISCONNECTED, Reply, Varlink};

use crate::Args;
use crate::wait_online_link::{Link, rtnl_process_link};

pub struct Manager {
    daemon: Daemon<Manager>,
    args: Args,

    pub links_by_index: IndexMap<i32, Link>,
    pub links_by_name: IndexMap<String, i32>,

    network_monitor: NetworkMonitor,

    varlink_client: Option<AttachedClient>,
    dns_configuration: Option<DnsConfiguration>,
    /// Of links that we have not seen yet.
    pub dns_configuration_by_link_index: IndexMap<i32, DnsConfiguration>,
}

application!(Manager, daemon);

fn link_in_command_line_interfaces(m: &Manager, link: &Link) -> bool {
    std::iter::once(&link.ifname)
        .chain(&link.altnames)
        .any(|n| m.args.interfaces.contains_key(n))
}

fn manager_ignore_link(m: &Manager, link: &Link) -> bool {
    // always ignore the loopback interface
    link.flags & libc::IFF_LOOPBACK as u32 != 0
        // if interfaces are given on the command line, ignore all others
        || (!m.args.interfaces.is_empty() && !link_in_command_line_interfaces(m, link))
        || !link.required_for_online
        // ignore interfaces we explicitly are asked to ignore
        || std::iter::once(&link.ifname).chain(&link.altnames).any(|n| strv_fnmatch(&m.args.ignore, n))
}

fn get_state_range(
    m: &Manager,
    l: &Link,
    from_cmdline: Option<LinkOperationalStateRange>,
) -> LinkOperationalStateRange {
    from_cmdline
        .or(m.args.required_operstate)
        .unwrap_or(l.required_operstate)
}

/// Returns false for a link that is not managed. The errors are
/// - `EAGAIN`: not processed by udev
/// - `EBUSY`: being processed by networkd
/// - `EADDRNOTAVAIL`: the requested conditions are not satisfied
fn manager_link_is_online(m: &Manager, l: &Link, range: LinkOperationalStateRange) -> Result<bool> {
    match l.state.as_deref() {
        // As long as there is no state, networkd has not detected the interface yet, and as long as it is pending,
        // networkd has not looked for a .network file. So we cannot know yet whether it is managed.
        state @ (None | Some("pending")) => {
            log_link_debug!(
                l,
                "link has not yet been processed by udev: setup state is {}.",
                strna(state)
            );
            return Err(Errno::EAGAIN);
        }
        Some("unmanaged") => {
            if !link_in_command_line_interfaces(m, l) {
                log_link_debug!(l, "link is not managed by networkd.");
                return Ok(false);
            }
        }
        Some("configured") => {}
        Some(state) => {
            log_link_debug!(
                l,
                "link is being processed by networkd: setup state is {state}."
            );
            return Err(Errno::EBUSY);
        }
    }

    if !range.contains(l.operational_state) {
        log_link_debug!(
            l,
            "Operational state '{}' is not in range ['{}':'{}']",
            l.operational_state,
            range.min,
            range.max
        );
        return Err(Errno::EADDRNOTAVAIL);
    }

    let (required_state, description) = if range.min < LinkOperationalState::Routable {
        (LinkAddressState::Degraded, "routable or link-local")
    } else {
        (LinkAddressState::Routable, "routable")
    };
    let required_family = if m.args.required_family.is_empty() {
        l.required_family
    } else {
        m.args.required_family
    };
    for (family, name, state) in [
        (AddressFamily::IPV4, "IPv4", l.ipv4_address_state),
        (AddressFamily::IPV6, "IPv6", l.ipv6_address_state),
    ] {
        if required_family.contains(family) && state < required_state {
            log_link_debug!(l, "No {description} {name} address is configured.");
            return Err(Errno::EADDRNOTAVAIL);
        }
    }

    if m.args.requires_dns {
        let Some(dns) = &l.dns_configuration else {
            log_link_debug!(l, "No DNS configuration yet");
            return Err(Errno::EADDRNOTAVAIL);
        };
        // If a link is configured with DNSDefaultRoute=yes, or is configured with the search domain '.', then require
        // link-specific DNS servers to be available. Otherwise, we check the global DNS configuration.
        if dns.default_route || dns.contains_search_domain(".") {
            if !dns.is_accessible() {
                log_link_debug!(l, "No link-specific DNS server is accessible.");
                return Err(Errno::EADDRNOTAVAIL);
            }
        } else if !m
            .dns_configuration
            .as_ref()
            .is_some_and(DnsConfiguration::is_accessible)
        {
            log_link_debug!(l, "No DNS server is accessible.");
            return Err(Errno::EADDRNOTAVAIL);
        }
    }

    log_link_debug!(l, "link is configured by networkd and online.");
    Ok(true)
}

/// Whether what we are waiting for is the case.
pub fn manager_configured(m: &Manager) -> bool {
    let any = m.args.any;

    if !m.args.interfaces.is_empty() {
        // wait for all the links given on the command line to appear
        for (ifname, range) in &m.args.interfaces {
            let Some(l) = m
                .links_by_name
                .get(ifname)
                .and_then(|i| m.links_by_index.get(i))
            else {
                if range.is_some_and(|r| r.min == LinkOperationalState::Missing) {
                    if any {
                        return true;
                    }
                } else {
                    log_debug!("still waiting for {ifname}");
                    if !any {
                        return false;
                    }
                }
                continue;
            };

            let online = manager_link_is_online(m, l, get_state_range(m, l, *range)) == Ok(true);
            if online == any {
                return online;
            }
        }

        // With '--any'   : no interface is ready    → return false
        // Without '--any': all interfaces are ready → return true
        return !any;
    }

    // wait for all links networkd manages
    let mut has_online = false;
    for l in m.links_by_index.values() {
        if manager_ignore_link(m, l) {
            log_link_debug!(l, "link is ignored");
            continue;
        }
        match manager_link_is_online(m, l, get_state_range(m, l, None)) {
            Ok(true) if any => return true,
            Ok(true) => has_online = true,
            // Unlike in the above loop, unmanaged interfaces are ignored here. Also, configured but offline interfaces
            // are ignored. See issue #29506.
            Ok(false) | Err(Errno::EADDRNOTAVAIL) => {}
            Err(_) if any => {}
            Err(_) => return false,
        }
    }

    // In this stage, drivers for interfaces may not be loaded yet, and there may be only lo. To avoid that we exit
    // earlier than that drivers are loaded, let's request at least one managed online interface exists. See issue #27822.
    !any && has_online
}

fn exit_if_configured(m: &mut Manager) {
    if manager_configured(m) {
        m.daemon.exit(0);
    }
}

fn manager_rtnl_listen(m: &mut Manager) -> Result {
    let on_rtnl_event: MatchHandler<Manager> = Rc::new(|m, message| {
        rtnl_process_link(m, message);
        exit_if_configured(m);
        Ok(true)
    });

    // First, subscribe to interfaces coming and going
    let rtnl = EventNetlink::new(Netlink::open()?);
    rtnl.attach_event(m, 0)?;
    rtnl.add_match(
        RTM_NEWLINK,
        Rc::clone(&on_rtnl_event),
        "wait-online-on-NEWLINK",
    )?;
    rtnl.add_match(RTM_DELLINK, on_rtnl_event, "wait-online-on-DELLINK")?;

    // Then, enumerate all links
    let mut req = Message::new_link(&rtnl, RTM_GETLINK, 0)?;
    req.set_request_dump(true)?;
    for message in rtnl.call_dump(&mut req, 0)? {
        rtnl_process_link(m, &message);
    }
    Ok(())
}

fn manager_network_monitor_listen(m: &mut Manager) -> Result {
    let fd = m.network_monitor.as_fd().as_raw_fd();
    m.daemon.event.add_io(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(|m: &mut Manager, _, _| {
            let _ = m.network_monitor.flush();
            m.links_by_index
                .values_mut()
                .for_each(Link::update_monitor_or_warn);
            exit_if_configured(m);
            Ok(())
        }),
    )?;
    Ok(())
}

fn on_dns_configuration_event(m: &mut Manager, reply: &Reply) {
    if let Some(error_id) = &reply.error_id {
        if error_id == ERROR_DISCONNECTED {
            log_debug!("DNS configuration monitor disconnected, reconnecting...");
            // If that fails, we go on without.
            let _ = manager_dns_configuration_listen(m);
        } else {
            log_warning!("DNS configuration event error, ignoring: {error_id}");
        }
        return;
    }

    let Some(configurations) = reply
        .parameters
        .get("configuration")
        .and_then(Value::as_array)
    else {
        log_warning!("DNS configuration JSON data does not have configuration key, ignoring.");
        return;
    };

    // Clear any existing link DNS configuration saved by the manager.
    m.dns_configuration_by_link_index.clear();

    for v in configurations {
        let c = match DnsConfiguration::from_json(v) {
            Ok(c) => c,
            Err(e) => {
                log_warning_errno!(e, "Failed to get DNS configuration JSON, ignoring");
                continue;
            }
        };
        if c.ifindex == 0 {
            m.dns_configuration = Some(c);
        } else if let Some(l) = m.links_by_index.get_mut(&c.ifindex) {
            l.dns_configuration = Some(c);
        } else if m.dns_configuration_by_link_index.contains_key(&c.ifindex) {
            log_warning_errno!(
                Errno::EEXIST,
                "Failed to save DNS configuration for link {}, ignoring",
                c.ifindex
            );
        } else {
            m.dns_configuration_by_link_index.insert(c.ifindex, c);
        }
    }

    exit_if_configured(m);
}

fn manager_dns_configuration_listen(m: &mut Manager) -> Result {
    if !m.args.requires_dns {
        return Ok(());
    }
    if let Some(old) = m.varlink_client.take() {
        old.close(m);
    }

    let mut vl = Varlink::connect_address("/run/systemd/resolve/io.systemd.Resolve.Monitor")
        .map_err(|e| log_error_errno!(e, "Failed to connect to io.systemd.Resolve.Monitor"))?;
    vl.set_relative_timeout(USEC_INFINITY);
    vl.observe(
        "io.systemd.Resolve.Monitor.SubscribeDNSConfiguration",
        Builder::new().boolean("allowInteractiveAuthentication", false),
    )
    .map_err(|e| log_error_errno!(e, "Failed to issue SubscribeDNSConfiguration"))?;

    let client = AttachedClient::attach(
        m,
        vl,
        0,
        Rc::new(|m: &mut Manager, _, reply| on_dns_configuration_event(m, &reply)),
    )
    .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    m.varlink_client = Some(client);
    Ok(())
}

impl Manager {
    pub fn new(args: Args) -> Result<Self> {
        let mut m = Self {
            daemon: Daemon::new()?,
            args,
            links_by_index: IndexMap::new(),
            links_by_name: IndexMap::new(),
            network_monitor: NetworkMonitor::new()?,
            varlink_client: None,
            dns_configuration: None,
            dns_configuration_by_link_index: IndexMap::new(),
        };
        let _ = set_signal_exit(&mut m);

        if m.args.timeout > 0 {
            let on_timeout = Rc::new(|m: &mut Manager, _, _| {
                m.daemon.exit_on_failure(Err(Errno::ETIMEDOUT));
                Ok(())
            });
            match m.daemon.event.add_time_relative(
                libc::CLOCK_BOOTTIME,
                m.args.timeout,
                0,
                on_timeout,
            ) {
                Err(Errno::EOVERFLOW) => {}
                r => drop(r?),
            }
        }
        m.daemon.set_watchdog();

        manager_network_monitor_listen(&mut m)?;
        manager_rtnl_listen(&mut m)?;
        manager_dns_configuration_listen(&mut m)?;
        Ok(m)
    }
}
