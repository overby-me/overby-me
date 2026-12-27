//! An interface of the DHCPv4 relay agent. Clients are downstream, the server is upstream.

use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::socket_address::{Sockaddr, bind, setsockopt_int};
use sd_basic::socket_util::{
    ReceivedMessage, cmsg_space, next_datagram_size_fd, recvmsg_safe, socket,
    socket_bind_to_ifindex, tos_to_priority,
};
use sd_basic::{Errno, Result};
use sd_event::{HasEventLoop, SourceId};

use crate::dhcp_protocol::DHCP_PORT_SERVER;
use crate::event_util::{event_source_disable_unref, event_source_get_io_fd, weak_handler};
use crate::network_common::Ifname;
use crate::sd_dhcp_relay::DhcpRelay;
use crate::tlv_util::Tlv;

macro_rules! log_dhcp_relay_interface {
    ($interface:expr, $($arg:tt)+) => { $crate::log_interface_prefix_full!("DHCPv4 relay: ", $interface, $($arg)+) };
}
/// The description of the error is appended.
macro_rules! log_dhcp_relay_interface_errno {
    ($interface:expr, $error:expr, $($arg:tt)+) => {
        $crate::log_interface_prefix_full_errno!("DHCPv4 relay: ", $interface, $error, $($arg)+)
    };
}
pub(crate) use log_dhcp_relay_interface;

/// For an upstream interface that stands for all interfaces which the relay does not know.
pub const DHCP_RELAY_IFINDEX_UNBOUND: i32 = -100;

const IPTOS_CLASS_CS6: u8 = 0xc0;

pub struct DhcpRelayInterface<M> {
    pub(crate) relay: Rc<DhcpRelay<M>>,
    pub(crate) upstream: bool,

    pub(crate) ifindex: i32,
    ifname: Ifname,

    /// Where packets are sent from. Usually an address of the interface, but if that has none, it can be one of another
    /// interface.
    pub(crate) address: Cell<Ipv4Addr>,
    address_prefixlen: Cell<u8>,
    pub(crate) subnet_broadcast: Cell<Ipv4Addr>,
    pub(crate) port: Cell<u16>,
    pub(crate) ip_service_type: Cell<u8>,
    /// What the tests want to be used for everything.
    #[cfg(test)]
    pub(crate) socket_fd: RefCell<Option<Rc<OwnedFd>>>,
    /// Only for sending packets to hardware addresses.
    pub(crate) raw_socket_fd: RefCell<Option<Rc<OwnedFd>>>,
    pub(crate) io_event_source: Cell<Option<SourceId>>,

    /// Only for upstream interfaces.
    pub(crate) priority: Cell<i32>,

    // The others are only for downstream interfaces.
    /// What the server sends its replies to, and also knows the network by. Usually the same as `address`, but it does
    /// not have to be an address of this host.
    pub(crate) gateway_address: Cell<Ipv4Addr>,
    // For the option RELAY_AGENT_INFORMATION.
    pub(crate) circuit_id: RefCell<Vec<u8>>,
    /// Virtual subnet selection.
    pub(crate) vss: RefCell<Vec<u8>>,
    pub(crate) extra_options: RefCell<Option<Tlv>>,
}

impl<M> Drop for DhcpRelayInterface<M> {
    fn drop(&mut self) {
        self.unregister();
        self.relay
            .interfaces
            .borrow_mut()
            .shift_remove(&self.ifindex);
    }
}

impl<M> DhcpRelayInterface<M> {
    fn unregister(&self) {
        if self.upstream {
            self.upstream_unregister()
        } else {
            self.downstream_unregister()
        }
    }
}

/// Where a packet has arrived, `struct in_pktinfo`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PacketInfo {
    pub ifindex: i32,
    pub address: Ipv4Addr,
}

impl PacketInfo {
    fn from_message(message: &ReceivedMessage) -> Option<Self> {
        let info = message.find(libc::IPPROTO_IP, libc::IP_PKTINFO)?;
        Some(Self {
            ifindex: i32::from_ne_bytes(*info.first_chunk()?),
            address: Ipv4Addr::from(*info.last_chunk::<4>()?),
        })
    }
}

impl<M: HasEventLoop + 'static> DhcpRelay<M> {
    /// `EEXIST` if there is one with that index.
    pub fn add_interface(
        self: &Rc<Self>,
        ifindex: i32,
        is_upstream: bool,
    ) -> Result<Rc<DhcpRelayInterface<M>>> {
        if ifindex <= 0 && !(ifindex == DHCP_RELAY_IFINDEX_UNBOUND && is_upstream) {
            return Err(Errno::EINVAL);
        }
        let mut interfaces = self.interfaces.borrow_mut();
        if interfaces.contains_key(&ifindex) {
            return Err(Errno::EEXIST);
        }
        let interface = Rc::new(DhcpRelayInterface {
            relay: self.clone(),
            upstream: is_upstream,
            ifindex,
            ifname: Ifname::default(),
            address: Cell::new(Ipv4Addr::UNSPECIFIED),
            address_prefixlen: Cell::new(0),
            subnet_broadcast: Cell::new(Ipv4Addr::UNSPECIFIED),
            // RFC 1542, section 5.4: the server sends its replies to this port too, not to that of clients.
            port: Cell::new(DHCP_PORT_SERVER),
            ip_service_type: Cell::new(IPTOS_CLASS_CS6),
            #[cfg(test)]
            socket_fd: RefCell::new(None),
            raw_socket_fd: RefCell::new(None),
            io_event_source: Cell::new(None),
            priority: Cell::new(0),
            gateway_address: Cell::new(Ipv4Addr::UNSPECIFIED),
            circuit_id: RefCell::default(),
            vss: RefCell::default(),
            extra_options: RefCell::new(None),
        });
        interfaces.insert(ifindex, Rc::downgrade(&interface));
        Ok(interface)
    }
}

impl<M: HasEventLoop + 'static> DhcpRelayInterface<M> {
    pub fn set_ifname(&self, ifname: &str) {
        self.ifname.set(Some(ifname.into()));
    }

    /// `sd_dhcp_relay_interface_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex)
    }

    /// Unspecified for none.
    pub fn set_address(&self, address: Ipv4Addr, prefixlen: u8) -> Result {
        self.assert_stopped()?;
        if prefixlen > 32 {
            return Err(Errno::EINVAL);
        }
        let host = Ipv4Addr::from(u32::MAX.checked_shr(prefixlen.into()).unwrap_or(0));
        let is_set = !address.is_unspecified();
        self.address.set(address);
        self.address_prefixlen
            .set(if is_set { prefixlen } else { 0 });
        self.subnet_broadcast
            .set(if is_set { address | host } else { address });
        Ok(())
    }

    /// The address and the length of the prefix, if they are set.
    pub fn get_address(&self) -> Option<(Ipv4Addr, u8)> {
        let address = self.address.get();
        (!address.is_unspecified()).then(|| (address, self.address_prefixlen.get()))
    }

    pub fn set_port(&self, port: u16) -> Result {
        self.assert_stopped()?;
        self.port.set(port);
        Ok(())
    }

    pub fn set_ip_service_type(&self, service_type: u8) -> Result {
        self.assert_stopped()?;
        self.ip_service_type.set(service_type);
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.io_event_source.get().is_some()
    }

    /// The settings can only be changed while the interface is stopped.
    pub(crate) fn assert_stopped(&self) -> Result {
        if self.is_running() {
            Err(Errno::EBUSY)
        } else {
            Ok(())
        }
    }

    fn open_socket(&self) -> Result<OwnedFd> {
        #[cfg(test)]
        if let Some(fd) = &*self.socket_fd.borrow() {
            return Ok(fd.try_clone().unwrap());
        }

        let fd = socket(
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )?;
        let tos = self.ip_service_type.get();
        if self.ifindex > 0 {
            socket_bind_to_ifindex(fd.as_fd(), self.ifindex)?;
        }
        setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
        setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_BROADCAST, 1)?;
        setsockopt_int(
            fd.as_fd(),
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            tos_to_priority(tos),
        )?;
        setsockopt_int(fd.as_fd(), libc::IPPROTO_IP, libc::IP_TOS, tos.into())?;
        setsockopt_int(fd.as_fd(), libc::IPPROTO_IP, libc::IP_PKTINFO, 1)?;
        bind(
            fd.as_fd(),
            &Sockaddr::from_in_addr(Ipv4Addr::UNSPECIFIED.into(), self.port.get()),
        )?;
        Ok(fd)
    }

    fn receive_message(self: &Rc<Self>, m: &mut M) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.io_event_source)?;
        let mut buf = match next_datagram_size_fd(fd) {
            Ok(n) => vec![0; n],
            Err(e) if errno_is_transient(e) || errno_is_disconnect(e) => return Ok(()),
            Err(e) => {
                log_dhcp_relay_interface_errno!(
                    self,
                    e,
                    "Failed to determine datagram size to read, ignoring"
                );
                return Ok(());
            }
        };
        let control_size = cmsg_space(size_of::<libc::in_pktinfo>());
        let received = match recvmsg_safe(fd, &mut buf, control_size, libc::MSG_DONTWAIT) {
            Ok(received) => received,
            Err(e) if errno_is_transient(e) || errno_is_disconnect(e) => return Ok(()),
            Err(e) => {
                log_dhcp_relay_interface_errno!(self, e, "Could not receive message, ignoring");
                return Ok(());
            }
        };
        buf.truncate(received.size);
        let pktinfo = PacketInfo::from_message(&received);
        let r = if self.upstream {
            self.upstream_process_message(m, &buf, pktinfo)
        } else {
            self.downstream_process_message(m, &buf, pktinfo)
        };
        if let Err(e) = r {
            log_dhcp_relay_interface_errno!(self, e, "Could not process message, ignoring");
        }
        Ok(())
    }

    /// `EADDRNOTAVAIL` if one of the addresses that it needs is not set, `EEXIST` if there is a downstream interface
    /// that replies could not be told apart from.
    pub fn start(self: &Rc<Self>, m: &mut M) -> Result {
        let priority = self.relay.event_priority.get().ok_or(Errno::EINVAL)?;
        if self.relay.server_address.get().is_unspecified()
            || (!self.upstream && self.address.get().is_unspecified())
            || (!self.upstream && self.gateway_address.get().is_unspecified())
        {
            return Err(Errno::EADDRNOTAVAIL);
        }
        if self.is_running() {
            return Ok(());
        }

        let fd = self.open_socket()?;
        let e = m.event_loop();
        let id = e.add_io_owned(
            fd,
            libc::EPOLLIN as u32,
            weak_handler(self, Self::receive_message),
        )?;
        e.set_description(id, "dhcp-relay-interface-io-event-source");
        e.set_priority(id, priority)
            .and_then(|()| {
                if self.upstream {
                    self.upstream_register()
                } else {
                    self.downstream_register()
                }
            })
            .inspect_err(|_| e.remove(id))?;
        self.io_event_source.set(Some(id));
        Ok(())
    }

    pub fn stop(&self, m: &mut M) {
        self.raw_socket_fd.take();
        event_source_disable_unref(m.event_loop(), &self.io_event_source);
        self.unregister();
    }

    /// Before the last reference is dropped.
    pub fn free(&self, m: &mut M) {
        self.stop(m);
    }
}
