//! What the DHCPv4 server gets from clients, and what it does about it.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::id128::Id128;
use sd_basic::siphash24::Siphash;
use sd_basic::socket_address::{Sockaddr, bind, setsockopt_int};
use sd_basic::socket_util::{
    ReceivedMessage, cmsg_space, next_datagram_size_fd, recvmsg_safe, socket,
    socket_bind_to_ifindex, tos_to_priority,
};
use sd_basic::time::{TripleTimestamp, USEC_PER_SEC, Usec, usec_add};
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::event_util::{event_source_disable_unref, event_source_get_io_fd, weak_handler};
use crate::ip_util::IPV4_MIN_REASSEMBLY_SIZE;
use crate::network_common::triple_timestamp_from_cmsg;
use crate::sd_dhcp_client_id::DhcpClientId;
use crate::sd_dhcp_server::{DhcpServer, log_dhcp_server, log_dhcp_server_errno};
use crate::sd_dhcp_server_lease::DhcpServerLease;
use crate::tlv_util::TlvFlags;

/// `DHCPRequest`
pub(crate) struct DhcpRequest {
    pub message: DhcpMessage,
    /// Of the sender. Empty for some kinds of interfaces.
    pub hw_addr: HwAddrData,
    pub timestamp: TripleTimestamp,
    /// Where the packet was sent to, if that is known.
    pub destination: Option<Ipv4Addr>,

    pub message_type: u8,
    pub client_id: DhcpClientId,
    /// Made from the hardware address. May not be set.
    pub client_id_by_header: DhcpClientId,
    /// Including the headers of IP and UDP.
    pub max_message_size: usize,
    /// Unspecified if the request has none.
    pub server_address: Ipv4Addr,
    pub lifetime: Usec,
    pub parameter_request_list: BTreeSet<u8>,

    /// What the client gets.
    pub static_lease: Option<DhcpServerLease>,
    pub address: Ipv4Addr,
}

impl DhcpRequest {
    pub fn new(message: DhcpMessage) -> Self {
        Self {
            message,
            hw_addr: HwAddrData::default(),
            timestamp: TripleTimestamp::now(),
            destination: None,
            message_type: 0,
            client_id: DhcpClientId::default(),
            client_id_by_header: DhcpClientId::default(),
            max_message_size: IPV4_MIN_REASSEMBLY_SIZE,
            server_address: Ipv4Addr::UNSPECIFIED,
            lifetime: 0,
            parameter_request_list: BTreeSet::new(),
            static_lease: None,
            address: Ipv4Addr::UNSPECIFIED,
        }
    }

    pub fn get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        if self.lifetime == 0 {
            return Err(Errno::ENODATA);
        }
        Ok(usec_add(self.timestamp.by_clock(clock), self.lifetime))
    }

    fn set_client_id(&mut self) -> Result {
        if let Ok(id) = self.message.get_option_client_id() {
            self.client_id = id;
        }

        // The types 0 and 255 mean something else in a client ID. InfiniBand has no address in the header.
        let header = &self.message.header;
        if !matches!(header.htype, 0 | u8::MAX) {
            let chaddr = header.chaddr.get(..header.hlen.into()).unwrap_or_default();
            let _ = self.client_id_by_header.set(header.htype, chaddr);
        }
        if !self.client_id.is_set() {
            self.client_id = self.client_id_by_header.clone();
        }
        // Leases are managed by client ID.
        if self.client_id.is_set() {
            Ok(())
        } else {
            Err(Errno::EBADMSG)
        }
    }

    fn set_server_identifier(&mut self) -> Result {
        match self
            .message
            .get_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER)
        {
            Ok(a) => self.server_address = a,
            Err(e) if matches!(self.message_type, DHCP_RELEASE | DHCP_DECLINE) => return Err(e),
            Err(_) => {}
        }
        Ok(())
    }

    fn set_lifetime<M>(&mut self, server: &DhcpServer<M>) {
        self.lifetime = self
            .message
            .get_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, true)
            .unwrap_or(0);
        if self.lifetime == 0 {
            self.lifetime = server.default_lease_time.get().max(30 * USEC_PER_SEC);
        }
        let max_lease_time = server.max_lease_time.get();
        if max_lease_time > 0 {
            self.lifetime = self.lifetime.min(max_lease_time);
        }
    }
}

impl<M: HasEventLoop + 'static> DhcpServer<M> {
    fn parse_message(&self, buf: &[u8]) -> Result<DhcpRequest> {
        let message = DhcpMessage::parse(buf, BOOTREQUEST, None, libc::ARPHRD_NONE, None)?;

        // A relay agent with our address must be malicious.
        if message.header.giaddr == self.address.get() {
            return Err(Errno::EBADMSG);
        }

        let mut req = DhcpRequest::new(message);
        req.hw_addr = req.message.get_hw_addr()?;
        req.message_type = req.message.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE)?;
        req.set_client_id()?;
        req.set_server_identifier()?;
        if let Ok(size) = req
            .message
            .get_option_u16(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE)
            && usize::from(size) >= IPV4_MIN_REASSEMBLY_SIZE
        {
            req.max_message_size = size.into();
        }
        req.set_lifetime(self);
        req.parameter_request_list = req
            .message
            .get_option_parameter_request_list()
            .unwrap_or_default();
        Ok(req)
    }

    fn ack(self: &Rc<Self>, m: &mut M, req: &DhcpRequest) -> Result<u8> {
        self.set_lease(req)?;
        let sent = self.send_reply(m, req, DHCP_ACK)?;
        self.on_lease_change(m);
        Ok(sent)
    }

    fn process_discover(self: &Rc<Self>, m: &mut M, req: &mut DhcpRequest) -> Result<u8> {
        let existing_address = self
            .bound_leases
            .borrow()
            .get(&req.client_id)
            .map(|lease| lease.address);
        let static_lease = self.get_static_lease(req);

        log_dhcp_server!(self, "DISCOVER (0x{:x})", req.message.header.xid);

        if let Some(static_lease) = static_lease {
            // Fails if another host has the address.
            self.get_bound_lease(req, static_lease.address)?;
            req.address = static_lease.address;
            req.static_lease = Some(static_lease);
        } else if let Some(address) = existing_address.filter(|a| self.address_is_in_pool(*a)) {
            req.address = address;
        } else {
            // A client is offered the same address if possible, even if we do not remember its lease: the search for a
            // free one starts at an offset that is derived from the client ID.
            const HASH_KEY: Id128 = Id128::make("0d1dfebdf124bdb347f1dd6e73219330");
            let client_id = req.client_id.get_raw()?;
            let mut state = Siphash::new(&HASH_KEY.bytes);
            state.compress(client_id.len().to_ne_bytes());
            state.compress(client_id);
            let hash = state.finalize().to_le();

            let (offset, size) = (self.pool_offset.get(), self.pool_size.get());
            let subnet = u32::from(self.subnet.get());
            let free = (0..size)
                .map(|i| hash.wrapping_add(i.into()) % u64::from(size))
                .map(|i| Ipv4Addr::from(subnet | offset.wrapping_add(i as u32)))
                .find(|a| self.address_available(*a));
            req.address = free.ok_or(Errno::EADDRNOTAVAIL)?;
        }

        // RFC 8925, section 3.3: this option takes precedence over the other.
        if self.rapid_commit.get()
            && req
                .message
                .get_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
                .is_ok()
            && !self.want_ipv6_only_preferred(req)
        {
            return self.ack(m, req);
        }
        self.send_reply(m, req, DHCP_OFFER)
    }

    /// Whether the client is renewing or rebinding, which is a matter of whether it has sent the request to our address
    /// or to all servers. If we do not know that, rebinding is the safe assumption.
    fn guess_client_state(&self, req: &DhcpRequest) -> Result<DhcpState> {
        let is_unicast = if req.message.header.giaddr.is_unspecified() {
            let broadcast = self.subnet.get() | !self.netmask.get();
            req.destination
                .is_some_and(|a| !a.is_broadcast() && a != broadcast)
        } else {
            // Relay agents always send to our address, but may tell how they have got the message.
            match req.message.get_option_sub_tlv(
                SD_DHCP_OPTION_RELAY_AGENT_INFORMATION,
                TlvFlags::DHCP4_SUBOPTION,
            ) {
                Ok(info) => matches!(
                    info.get_full(SD_DHCP_RELAY_AGENT_FLAGS.into(), 1),
                    Ok([flags]) if flags & DHCP_RELAY_AGENT_FLAG_UNICAST != 0
                ),
                Err(Errno::ENODATA) => false,
                Err(e) => return Err(e),
            }
        };
        Ok(if is_unicast {
            DhcpState::Renewing
        } else {
            DhcpState::Rebinding
        })
    }

    fn process_request(self: &Rc<Self>, m: &mut M, req: &mut DhcpRequest) -> Result<u8> {
        let static_lease = self.get_static_lease(req);
        let ciaddr = req.message.header.ciaddr;
        let requested = req
            .message
            .get_option_address(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS);
        let requested_address = || match requested {
            Ok(a) if a.is_unspecified() => Err(Errno::EBADMSG),
            r => r,
        };

        // See RFC 2131, section 4.3.2.
        let (state, address) = if !req.server_address.is_unspecified() {
            if req.server_address != self.address.get() {
                return Ok(0);
            }
            if !ciaddr.is_unspecified() {
                return Err(Errno::EBADMSG);
            }
            (DhcpState::Selecting, requested_address()?)
        } else if !ciaddr.is_unspecified() {
            let state = self.guess_client_state(req)?;
            if requested.is_ok() {
                return Err(Errno::EBADMSG);
            }
            (state, ciaddr)
        } else {
            (DhcpState::InitReboot, requested_address()?)
        };

        log_dhcp_server!(self, "REQUEST ({}) (0x{:x})", state, req.message.header.xid);

        // A client that is rebinding asks all servers, and refusing would interfere with the one that has the address.
        // One that is rebooting asks all of them too, but if we refuse, it starts over without waiting for a timeout.
        let nak = |m: &mut M, req: &DhcpRequest| {
            if state == DhcpState::Rebinding {
                Ok(0)
            } else {
                self.send_reply(m, req, DHCP_NAK)
            }
        };

        // Does another host have the address?
        if self.get_bound_lease(req, address).is_err() {
            return nak(m, req);
        }
        if let Some(static_lease) = static_lease {
            if static_lease.address != address {
                return nak(m, req);
            }
            req.static_lease = Some(static_lease);
            req.address = address;
            return self.ack(m, req);
        }
        if self.address_is_in_pool(address) {
            req.address = address;
            return self.ack(m, req);
        }
        nak(m, req)
    }

    fn process_decline(&self, req: &DhcpRequest) -> Result<u8> {
        // Otherwise it is for another server.
        if req.server_address == self.address.get() {
            let e = req.message.get_option_string(SD_DHCP_OPTION_ERROR_MESSAGE);
            log_dhcp_server!(
                self,
                "DECLINE (0x{:x}): {}",
                req.message.header.xid,
                e.as_deref().unwrap_or("n/a")
            );
        }
        Ok(0)
    }

    fn process_release(self: &Rc<Self>, m: &mut M, req: &DhcpRequest) -> Result<u8> {
        if req.server_address != self.address.get() {
            return Ok(0);
        }
        let existing = self
            .bound_leases
            .borrow()
            .get(&req.client_id)
            .map(|lease| lease.address);
        let Some(address) = existing else {
            return Ok(0);
        };
        if address != req.message.header.ciaddr {
            return Err(Errno::EBADMSG);
        }
        self.bound_leases.borrow_mut().remove(&req.client_id);
        self.on_lease_change(m);
        log_dhcp_server!(self, "RELEASE (0x{:x})", req.message.header.xid);
        Ok(0)
    }

    /// The type of the message that was sent in reply, 0 if there was none.
    pub(crate) fn process_message(
        self: &Rc<Self>,
        m: &mut M,
        buf: &[u8],
        received: Option<&ReceivedMessage>,
    ) -> Result<u8> {
        let mut req = self.parse_message(buf)?;
        if let Some(received) = received {
            req.timestamp = triple_timestamp_from_cmsg(received);
            // The last member of struct in_pktinfo.
            let info = received.find(libc::IPPROTO_IP, libc::IP_PKTINFO);
            req.destination = info
                .and_then(|i| i.last_chunk::<4>())
                .map(|a| Ipv4Addr::from(*a));
        }

        self.cleanup_expired_leases(m.event_loop());

        match req.message_type {
            DHCP_DISCOVER => self.process_discover(m, &mut req),
            DHCP_REQUEST => self.process_request(m, &mut req),
            DHCP_DECLINE => self.process_decline(&req),
            DHCP_RELEASE => self.process_release(m, &req),
            _ => Ok(0),
        }
    }

    fn receive_message(self: &Rc<Self>, m: &mut M) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.io_event_source)?;
        let mut buf = match next_datagram_size_fd(fd) {
            Ok(n) => vec![0; n],
            Err(e) if errno_is_transient(e) || errno_is_disconnect(e) => return Ok(()),
            Err(e) => {
                log_dhcp_server_errno!(
                    self,
                    e,
                    "Failed to determine datagram size to read, ignoring"
                );
                return Ok(());
            }
        };
        let control_size =
            cmsg_space(size_of::<libc::timeval>()) + cmsg_space(size_of::<libc::in_pktinfo>());
        let received = match recvmsg_safe(fd, &mut buf, control_size, 0) {
            Ok(received) => received,
            Err(e) if errno_is_transient(e) || errno_is_disconnect(e) => return Ok(()),
            Err(e) => {
                log_dhcp_server_errno!(self, e, "Could not receive message, ignoring");
                return Ok(());
            }
        };
        buf.truncate(received.size);
        if let Err(e) = self.process_message(m, &buf, Some(&received)) {
            log_dhcp_server_errno!(self, e, "Couldn't process incoming message, ignoring");
        }
        Ok(())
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
        socket_bind_to_ifindex(fd.as_fd(), self.ifindex)?;
        setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_TIMESTAMP, 1)?;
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
            &Sockaddr::from_in_addr(Ipv4Addr::UNSPECIFIED.into(), DHCP_PORT_SERVER),
        )?;
        Ok(fd)
    }

    pub(crate) fn setup_io_event_source(self: &Rc<Self>, m: &mut M) -> Result {
        let priority = self.event_priority.get().ok_or(Errno::EINVAL)?;
        let fd = self.open_socket()?;
        let e = m.event_loop();
        let id = e.add_io_owned(
            fd,
            libc::EPOLLIN as u32,
            weak_handler(self, Self::receive_message),
        )?;
        e.set_priority(id, priority).inspect_err(|_| e.remove(id))?;
        e.set_description(id, "dhcp-server-io");
        event_source_disable_unref(e, &self.io_event_source);
        self.io_event_source.set(Some(id));
        Ok(())
    }
}
