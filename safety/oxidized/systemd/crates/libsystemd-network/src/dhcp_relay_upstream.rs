//! The side of the DHCPv4 relay agent that the server is on.

use std::cmp::Reverse;
use std::rc::{Rc, Weak};

use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::dhcp_relay_interface::{DhcpRelayInterface, PacketInfo, log_dhcp_relay_interface};
use crate::event_util::event_source_get_io_fd;
use crate::sd_dhcp_relay::DhcpRelay;

impl<M> DhcpRelayInterface<M> {
    pub(crate) fn upstream_unregister(&self) {
        self.relay
            .upstream_interfaces
            .borrow_mut()
            .retain(|i| !std::ptr::eq(i.as_ptr(), self));
    }
}

impl<M> DhcpRelay<M> {
    /// The one that messages of clients are sent to.
    pub(crate) fn upstream_get(&self) -> Result<Rc<DhcpRelayInterface<M>>> {
        let interfaces = self.upstream_interfaces.borrow();
        let interface = interfaces
            .iter()
            .filter_map(Weak::upgrade)
            .min_by_key(|i| Reverse(i.priority.get()));
        interface.ok_or(Errno::ENETDOWN)
    }
}

impl<M: HasEventLoop + 'static> DhcpRelayInterface<M> {
    /// The higher, the better.
    pub fn upstream_set_priority(&self, priority: i32) -> Result {
        if !self.upstream {
            return Err(Errno::EINVAL);
        }
        self.assert_stopped()?;
        self.priority.set(priority);
        Ok(())
    }

    pub(crate) fn upstream_register(self: &Rc<Self>) -> Result {
        self.relay
            .upstream_interfaces
            .borrow_mut()
            .push(Rc::downgrade(self));
        Ok(())
    }

    pub(crate) fn upstream_process_message(
        &self,
        m: &mut M,
        buf: &[u8],
        pktinfo: Option<PacketInfo>,
    ) -> Result {
        // What arrives on an interface that we know is not for the one that stands for the others.
        if self.ifindex < 0
            && pktinfo.is_some_and(|p| {
                p.ifindex > 0 && self.relay.interfaces.borrow().contains_key(&p.ifindex)
            })
        {
            return Ok(());
        }

        let mut message = DhcpMessage::parse(buf, BOOTREPLY, None, libc::ARPHRD_NONE, None)?;
        let giaddr = message.header.giaddr;
        if giaddr.is_unspecified() {
            // It is for a client, not for a relay agent.
            return Ok(());
        }
        if pktinfo.is_some_and(|p| p.address != giaddr) {
            return Err(Errno::EBADMSG);
        }
        log_dhcp_relay_interface!(self, "Received BOOTREPLY (0x{:x})", message.header.xid);

        let downstream = self.relay.downstream_get(&message)?;
        // RFC 3046, section 2.1: the option must not get to the client.
        message.remove_option(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION);
        downstream.downstream_send_message(m, &message)
    }

    pub(crate) fn upstream_send_message(&self, m: &mut M, message: &DhcpMessage) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.io_event_source)?;
        let server_address = self.relay.server_address.get();
        message.send_udp(
            fd,
            self.address.get(),
            server_address,
            self.relay.server_port.get(),
        )?;
        log_dhcp_relay_interface!(
            self,
            "Forwarded BOOTREQUEST (0x{:x}) to {} (UDP).",
            message.header.xid,
            server_address
        );
        Ok(())
    }
}
