//! `src/nspawn/nspawn-expose-ports.c`: ports of the host that lead to the container.

use std::net::IpAddr;
use std::os::fd::{AsFd, BorrowedFd};
use std::rc::Rc;

use sd_basic::af_list::af_to_name;
use sd_basic::parse_util::parse_ip_port;
use sd_basic::socket_util::{receive_one_fd, send_one_fd, socket};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno};
use sd_event::HasEventLoop;
use sd_machine_shared::local_addresses::local_addresses;
use sd_netlink::firewall_util::fw_nftables_add_local_dnat;
use sd_netlink::netlink_types_rtnl::{RTM_DELADDR, RTM_NEWADDR};
use sd_netlink::{EventNetlink, Netlink};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExposePort {
    /// `IPPROTO_TCP` or `IPPROTO_UDP`
    pub protocol: i32,
    pub host_port: u16,
    pub container_port: u16,
}

/// `EEXIST` if the port of the host is taken already.
pub fn expose_port_parse(l: &mut Vec<ExposePort>, s: &str) -> Result {
    let (protocol, e) = if let Some(e) = s.strip_prefix("tcp:") {
        (libc::IPPROTO_TCP, e)
    } else if let Some(e) = s.strip_prefix("udp:") {
        (libc::IPPROTO_UDP, e)
    } else {
        (libc::IPPROTO_TCP, s)
    };

    let (host_port, container_port) = match e.split_once(':') {
        Some((host, container)) => (
            parse_ip_port(host).map_err(|_e| Errno::EINVAL)?,
            parse_ip_port(container)?,
        ),
        None => {
            let port = parse_ip_port(e)?;
            (port, port)
        }
    };

    if l.iter()
        .any(|p| p.protocol == protocol && p.host_port == host_port)
    {
        return Err(Errno::EEXIST);
    }
    l.insert(
        0,
        ExposePort {
            protocol,
            host_port,
            container_port,
        },
    );
    Ok(())
}

fn warn_firewall(r: Result, af: i32) {
    if let Err(e) = r {
        log_warning_errno!(
            e,
            "Failed to modify {} firewall",
            af_to_name(af).unwrap_or_default()
        );
    }
}

/// Takes the ports back that lead to `exposed`.
pub fn expose_port_flush(
    nfnl: Option<&Netlink>,
    l: &[ExposePort],
    af: i32,
    exposed: &mut Option<IpAddr>,
) {
    let (Some(nfnl), false) = (nfnl, l.is_empty()) else {
        return;
    };
    let Some(address) = exposed.take() else {
        return;
    };

    log_debug!("Lost IP address.");

    for p in l {
        let r = fw_nftables_add_local_dnat(
            nfnl,
            false,
            p.protocol,
            p.host_port,
            address,
            p.container_port,
            None,
        );
        warn_firewall(r, af);
    }
}

/// Called whenever an address is added or removed inside of the container.
pub fn expose_port_execute(
    rtnl: &Netlink,
    nfnl: &Netlink,
    l: &[ExposePort],
    af: i32,
    exposed: &mut Option<IpAddr>,
) -> Result {
    if l.is_empty() {
        return Ok(());
    }

    let addresses = local_addresses(Some(rtnl), 0, af)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate local addresses"))?;
    let Some(new_exposed) = addresses
        .first()
        .filter(|a| a.scope < libc::RT_SCOPE_LINK)
        .map(|a| a.address)
    else {
        expose_port_flush(Some(nfnl), l, af, exposed);
        return Ok(());
    };
    if *exposed == Some(new_exposed) {
        return Ok(());
    }

    log_debug!("New container IP is {new_exposed}.");

    for p in l {
        let r = fw_nftables_add_local_dnat(
            nfnl,
            true,
            p.protocol,
            p.host_port,
            new_exposed,
            p.container_port,
            *exposed,
        );
        warn_firewall(r, af);
    }

    *exposed = Some(new_exposed);
    Ok(())
}

/// The child opens the socket, since it is in the network namespace, and the parent uses it.
pub fn expose_port_send_rtnl(send_fd: BorrowedFd) -> Result {
    let flags = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let fd = socket(libc::AF_NETLINK, flags, libc::NETLINK_ROUTE)
        .map_err(|e| log_error_errno!(e, "Failed to allocate container netlink"))?;
    send_one_fd(send_fd, fd.as_fd(), 0)
        .map_err(|e| log_error_errno!(e, "Failed to send netlink fd"))
}

pub type AddressHandler<M> = Rc<dyn Fn(&mut M, &Netlink)>;

/// The other end of `expose_port_send_rtnl()`: calls `handler` when an address in the container is added
/// or removed.
pub fn expose_port_watch_rtnl<M: HasEventLoop + 'static>(
    state: &mut M,
    recv_fd: BorrowedFd,
    handler: &AddressHandler<M>,
) -> Result<EventNetlink<M>> {
    let fd =
        receive_one_fd(recv_fd, 0).map_err(|e| log_error_errno!(e, "Failed to recv netlink fd"))?;
    let rtnl =
        Netlink::open_fd(fd).map_err(|e| log_error_errno!(e, "Failed to create rtnl object"))?;
    let rtnl = EventNetlink::new(rtnl);
    for (type_, name, description) in [
        (RTM_NEWADDR, "RTM_NEWADDR", "nspawn-NEWADDR"),
        (RTM_DELADDR, "RTM_DELADDR", "nspawn-DELADDR"),
    ] {
        let (nl, handler) = ((*rtnl).clone(), handler.clone());
        rtnl.add_match(
            type_,
            Rc::new(move |m, _| {
                handler(m, &nl);
                Ok(true)
            }),
            description,
        )
        .map_err(|e| log_error_errno!(e, "Failed to subscribe to {name} messages"))?;
    }
    rtnl.attach_event(state, 0)
        .map_err(|e| log_error_errno!(e, "Failed to add to event loop"))?;
    Ok(rtnl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        let mut l = Vec::new();
        expose_port_parse(&mut l, "tcp:80:8080").unwrap();
        expose_port_parse(&mut l, "udp:80").unwrap();
        expose_port_parse(&mut l, "443:44").unwrap();
        assert_eq!(expose_port_parse(&mut l, "80"), Err(Errno::EEXIST));
        assert_eq!(expose_port_parse(&mut l, "icmp:80"), Err(Errno::EINVAL));
        assert_eq!(expose_port_parse(&mut l, "80:0"), Err(Errno::EINVAL));
        let port = |protocol, host_port, container_port| ExposePort {
            protocol,
            host_port,
            container_port,
        };
        assert_eq!(l, [port(6, 443, 44), port(17, 80, 80), port(6, 80, 8080)]);
    }
}
