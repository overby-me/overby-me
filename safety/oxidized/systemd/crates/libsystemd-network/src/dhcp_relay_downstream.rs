//! The side of the DHCPv4 relay agent that clients are on.

use std::net::Ipv4Addr;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::{Rc, Weak};

use sd_basic::ether_addr_util::{HwAddrData, hw_addr_is_null};
use sd_basic::socket_address::setsockopt_int;
use sd_basic::socket_util::{socket, tos_to_priority};
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::dhcp_relay_interface::{DhcpRelayInterface, PacketInfo, log_dhcp_relay_interface};
use crate::event_util::event_source_get_io_fd;
use crate::sd_dhcp_relay::DhcpRelay;
use crate::tlv_util::{Tlv, TlvFlags};

/// RFC 1542, section 4.1.1.
const MAX_HOPS: u8 = 16;

/// What tells the interface that a reply is for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DownstreamKey {
    gateway_address: Ipv4Addr,
    circuit_id: Vec<u8>,
    vss: Vec<u8>,
}

impl<M> DhcpRelayInterface<M> {
    fn downstream_key(&self) -> DownstreamKey {
        DownstreamKey {
            gateway_address: self.gateway_address.get(),
            circuit_id: self.circuit_id.borrow().clone(),
            vss: self.vss.borrow().clone(),
        }
    }

    pub(crate) fn downstream_unregister(&self) {
        // The key may be that of another one.
        self.relay
            .downstream_interfaces
            .borrow_mut()
            .retain(|_, i| !std::ptr::eq(i.as_ptr(), self));
    }
}

impl<M> DhcpRelay<M> {
    /// The interface that a message from the server is for. `ENODEV` if there is none, `ENOTUNIQ` if there are several.
    pub(crate) fn downstream_get(
        &self,
        message: &DhcpMessage,
    ) -> Result<Rc<DhcpRelayInterface<M>>> {
        // RFC 3046, section 2.2: servers that know the option send it back as it is.
        let agent_info = match message.get_option_sub_tlv(
            SD_DHCP_OPTION_RELAY_AGENT_INFORMATION,
            TlvFlags::DHCP4_SUBOPTION,
        ) {
            Err(Errno::ENODATA) => None,
            r => Some(r?),
        };
        let sub_option = |tag: u8| {
            let data = agent_info
                .as_ref()
                .and_then(|info| info.get(tag.into()).ok());
            data.unwrap_or_default().to_vec()
        };
        let key = DownstreamKey {
            gateway_address: message.header.giaddr,
            circuit_id: sub_option(SD_DHCP_RELAY_AGENT_CIRCUIT_ID),
            vss: sub_option(SD_DHCP_RELAY_AGENT_VIRTUAL_SUBNET_SELECTION),
        };
        let interfaces = self.downstream_interfaces.borrow();
        if let Some(interface) = interfaces.get(&key).and_then(Weak::upgrade) {
            return Ok(interface);
        }

        // Others do not, and then all we have is the address, which several interfaces may share.
        let mut same_gateway = interfaces
            .iter()
            .filter(|(k, _)| k.gateway_address == key.gateway_address);
        match (same_gateway.next(), same_gateway.next()) {
            (Some((_, interface)), None) => interface.upgrade().ok_or(Errno::ENODEV),
            (Some(_), Some(_)) => Err(Errno::ENOTUNIQ),
            (None, _) => Err(Errno::ENODEV),
        }
    }
}

impl<M: HasEventLoop + 'static> DhcpRelayInterface<M> {
    fn assert_downstream_stopped(&self) -> Result {
        if self.upstream {
            Err(Errno::EINVAL)
        } else {
            self.assert_stopped()
        }
    }

    /// Empty for none.
    pub fn downstream_set_circuit_id(&self, id: &[u8]) -> Result {
        self.assert_downstream_stopped()?;
        *self.circuit_id.borrow_mut() = id.to_vec();
        Ok(())
    }

    /// Empty for none.
    pub fn downstream_set_virtual_subnet_selection(&self, vss: &[u8]) -> Result {
        self.assert_downstream_stopped()?;
        *self.vss.borrow_mut() = vss.to_vec();
        Ok(())
    }

    pub fn downstream_set_extra_options(&self, options: Option<Tlv>) -> Result {
        self.assert_downstream_stopped()?;
        *self.extra_options.borrow_mut() = options;
        Ok(())
    }

    /// Unspecified for none.
    pub fn downstream_set_gateway_address(&self, address: Ipv4Addr) -> Result {
        self.assert_downstream_stopped()?;
        self.gateway_address.set(address);
        Ok(())
    }

    pub(crate) fn downstream_register(self: &Rc<Self>) -> Result {
        match self
            .relay
            .downstream_interfaces
            .borrow_mut()
            .entry(self.downstream_key())
        {
            indexmap::map::Entry::Occupied(_) => Err(Errno::EEXIST),
            indexmap::map::Entry::Vacant(e) => {
                e.insert(Rc::downgrade(self));
                Ok(())
            }
        }
    }

    fn downstream_append_relay_agent_information(
        &self,
        message: &mut DhcpMessage,
        pktinfo: Option<PacketInfo>,
    ) -> Result {
        let mut tlv = Tlv::new(TlvFlags::DHCP4_SUBOPTION);
        let address = self.address.get();
        let mut append = |tag: u8, data: &[u8]| tlv.append(tag.into(), data);

        let circuit_id = self.circuit_id.borrow();
        if !circuit_id.is_empty() {
            append(SD_DHCP_RELAY_AGENT_CIRCUIT_ID, &circuit_id)?;
        }
        let vss = self.vss.borrow();
        if !vss.is_empty() {
            append(SD_DHCP_RELAY_AGENT_VIRTUAL_SUBNET_SELECTION, &vss)?;
        }
        if address != self.gateway_address.get() {
            // RFC 3527, section 3: the network of the client if the gateway address is one of another network.
            append(SD_DHCP_RELAY_AGENT_LINK_SELECTION, &address.octets())?;
        }
        if let Some(options) = &*self.extra_options.borrow() {
            tlv.append_tlv(options)?;
        }

        let mut append = |tag: u8, data: &[u8]| tlv.append(tag.into(), data);
        let remote_id = self.relay.remote_id.borrow();
        if !remote_id.is_empty() {
            append(SD_DHCP_RELAY_AGENT_REMOTE_ID, &remote_id)?;
        }
        if self.relay.server_identifier_override.get() {
            append(
                SD_DHCP_RELAY_AGENT_SERVER_IDENTIFIER_OVERRIDE,
                &address.octets(),
            )?;
            // RFC 5107, section 4: the server has to know which kind of message it was, as clients now also renew
            // through us.
            let is_unicast = pktinfo.is_some_and(|p| {
                !p.address.is_broadcast() && p.address != self.subnet_broadcast.get()
            });
            append(
                SD_DHCP_RELAY_AGENT_FLAGS,
                &[if is_unicast {
                    DHCP_RELAY_AGENT_FLAG_UNICAST
                } else {
                    0
                }],
            )?;
        }
        if let Some(options) = &*self.relay.extra_options.borrow() {
            tlv.append_tlv(options)?;
        }

        message.append_option_sub_tlv(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION, &tlv)
    }

    pub(crate) fn downstream_process_message(
        &self,
        m: &mut M,
        buf: &[u8],
        pktinfo: Option<PacketInfo>,
    ) -> Result {
        let mut message = DhcpMessage::parse(buf, BOOTREQUEST, None, libc::ARPHRD_NONE, None)?;
        if message.header.hops > MAX_HOPS {
            return Ok(());
        }
        message.header.hops += 1;

        let giaddr = message.header.giaddr;
        if giaddr.is_unspecified() {
            message.header.giaddr = self.gateway_address.get();
            // RFC 3046, section 2.1: we are the first relay agent, so nobody but the client can have added it.
            if message.has_option(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION) {
                return Err(Errno::EBADMSG);
            }
            self.downstream_append_relay_agent_information(&mut message, pktinfo)?;
        } else {
            // Another relay agent was first, and has added all that is needed. RFC 3046, section 2.1.1: it must not
            // claim to be us.
            let interfaces = self.relay.interfaces.borrow();
            let mut downstream = interfaces
                .values()
                .filter_map(Weak::upgrade)
                .filter(|i| !i.upstream);
            if downstream.any(|i| giaddr == i.address.get() || giaddr == i.gateway_address.get()) {
                return Err(Errno::EBADMSG);
            }
        }

        log_dhcp_relay_interface!(self, "Received BOOTREQUEST (0x{:x})", message.header.xid);
        self.relay
            .upstream_get()?
            .upstream_send_message(m, &message)
    }

    /// Only for sending, so it has neither a protocol nor an address. The interface is given along with each packet.
    fn downstream_acquire_raw_socket(&self) -> Result<Rc<OwnedFd>> {
        #[cfg(test)]
        if let Some(fd) = &*self.socket_fd.borrow() {
            return Ok(fd.clone());
        }

        if let Some(fd) = &*self.raw_socket_fd.borrow() {
            return Ok(fd.clone());
        }
        let fd = socket(
            libc::AF_PACKET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )?;
        let priority = tos_to_priority(self.ip_service_type.get());
        setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PRIORITY, priority)?;
        Ok(self.raw_socket_fd.borrow_mut().insert(Rc::new(fd)).clone())
    }

    fn downstream_send_l2_unicast(&self, message: &DhcpMessage, hw_addr: &HwAddrData) -> Result {
        let yiaddr = message.header.yiaddr;
        message.send_raw(
            self.downstream_acquire_raw_socket()?.as_fd(),
            self.ifindex,
            self.address.get(),
            self.port.get(),
            hw_addr,
            yiaddr,
            DHCP_PORT_CLIENT,
            self.ip_service_type.get().into(),
        )?;
        log_dhcp_relay_interface!(
            self,
            "Forwarded BOOTREPLY (0x{:x}) to {} (L2 unicast).",
            message.header.xid,
            yiaddr
        );
        Ok(())
    }

    fn downstream_send_udp(&self, m: &mut M, message: &DhcpMessage, address: Ipv4Addr) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.io_event_source)?;
        message.send_udp(fd, self.address.get(), address, DHCP_PORT_CLIENT)?;
        log_dhcp_relay_interface!(
            self,
            "Forwarded BOOTREPLY (0x{:x}) to {} (UDP).",
            message.header.xid,
            address
        );
        Ok(())
    }

    /// Sends the message of a server to the client. See RFC 2131, section 4.1.
    pub(crate) fn downstream_send_message(&self, m: &mut M, message: &DhcpMessage) -> Result {
        let header = &message.header;
        if message.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE)? == DHCP_NAK {
            return self.downstream_send_udp(m, message, Ipv4Addr::BROADCAST);
        }
        if !header.ciaddr.is_unspecified() {
            return self.downstream_send_udp(m, message, header.ciaddr);
        }

        // Even without the flag we have to broadcast if we do not know the hardware address, as for InfiniBand.
        let hw_addr = if message.has_broadcast_flag() || header.yiaddr.is_unspecified() {
            HwAddrData::default()
        } else {
            message.get_hw_addr()?
        };
        if hw_addr_is_null(&hw_addr) {
            return self.downstream_send_udp(m, message, Ipv4Addr::BROADCAST);
        }
        self.downstream_send_l2_unicast(message, &hw_addr)
    }
}
