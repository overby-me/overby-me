//! What the DHCPv4 server sends to clients.

use std::net::Ipv4Addr;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::ether_addr_util::{HwAddrData, hw_addr_is_null};
use sd_basic::random_util::random_u32;
use sd_basic::socket_address::setsockopt_int;
use sd_basic::socket_util::{socket, tos_to_priority};
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::dhcp_server_request::DhcpRequest;
use crate::event_util::event_source_get_io_fd;
use crate::sd_dhcp_lease::DhcpLeaseServerType;
use crate::sd_dhcp_server::{DhcpServer, log_dhcp_server, log_dhcp_server_errno};
use crate::sd_dhcp_server_lease::DhcpServerLease;
use crate::tlv_util::TlvFlags;

impl<M: HasEventLoop + 'static> DhcpServer<M> {
    /// Only for sending, so it has neither a protocol nor an address. The interface is given along with each packet.
    fn acquire_raw_socket(&self) -> Result<Rc<OwnedFd>> {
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

    fn send_unicast_raw(&self, hw_addr: &HwAddrData, message: &DhcpMessage) -> Result {
        message.send_raw(
            self.acquire_raw_socket()?.as_fd(),
            self.ifindex,
            self.address.get(),
            DHCP_PORT_SERVER,
            hw_addr,
            message.header.yiaddr,
            DHCP_PORT_CLIENT,
            self.ip_service_type.get().into(),
        )
    }

    fn send_udp(&self, m: &mut M, address: Ipv4Addr, port: u16, message: &DhcpMessage) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.io_event_source)?;
        message.send_udp(fd, self.address.get(), address, port)
    }

    /// See RFC 2131, section 4.1.
    fn send_message(&self, m: &mut M, message_type: u8, message: &DhcpMessage) -> Result {
        let header = &message.header;
        if !header.giaddr.is_unspecified() {
            return self.send_udp(m, header.giaddr, DHCP_PORT_SERVER, message);
        }
        if message_type == DHCP_NAK {
            return self.send_udp(m, Ipv4Addr::BROADCAST, DHCP_PORT_CLIENT, message);
        }
        if !header.ciaddr.is_unspecified() {
            return self.send_udp(m, header.ciaddr, DHCP_PORT_CLIENT, message);
        }

        // Even without the flag we have to broadcast if we do not know the hardware address, as for InfiniBand.
        let hw_addr = if message.has_broadcast_flag() || header.yiaddr.is_unspecified() {
            HwAddrData::default()
        } else {
            message.get_hw_addr()?
        };
        if hw_addr_is_null(&hw_addr) {
            return self.send_udp(m, Ipv4Addr::BROADCAST, DHCP_PORT_CLIENT, message);
        }
        self.send_unicast_raw(&hw_addr, message)
    }

    /// RFC 8925, section 3.3: only those that ask for the option get it.
    pub(crate) fn want_ipv6_only_preferred(&self, req: &DhcpRequest) -> bool {
        req.parameter_request_list
            .contains(&SD_DHCP_OPTION_IPV6_ONLY_PREFERRED)
            && self.ipv6_only_preferred_usec.get() > 0
    }

    fn new_reply(&self, req: &DhcpRequest, message_type: u8) -> Result<DhcpMessage> {
        let request = &req.message.header;
        let mut message = DhcpMessage::new();
        message.init_header(
            BOOTREPLY,
            request.xid,
            request.htype.into(),
            Some(&req.hw_addr),
        )?;
        message.header.giaddr = request.giaddr;

        // RFC 2131, section 4.3.2: unicast may not reach a client that is refused, its address may be wrong.
        message.set_broadcast_flag(
            req.message.has_broadcast_flag()
                || !request.giaddr.is_unspecified()
                || message_type == DHCP_NAK,
        );

        message.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, message_type)?;
        message.append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, self.address.get())?;
        if message_type == DHCP_NAK {
            return Ok(message);
        }

        message.header.yiaddr = req.address;
        message.header.siaddr = self.boot_server_address.get();
        if message_type == DHCP_ACK {
            message.header.ciaddr = request.ciaddr;
        }

        message.append_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, req.lifetime)?;
        message.append_option_address(SD_DHCP_OPTION_SUBNET_MASK, self.netmask.get())?;
        if let Some(router) = self.router_address.get() {
            let router = if router.is_unspecified() {
                self.address.get()
            } else {
                router
            };
            message.append_option_address(SD_DHCP_OPTION_ROUTER, router)?;
        }
        if let Some(name) = &*self.boot_server_name.borrow() {
            message.append_option_string(SD_DHCP_OPTION_BOOT_SERVER_NAME, name)?;
        }
        if let Some(filename) = &*self.boot_filename.borrow() {
            message.append_option_string(SD_DHCP_OPTION_BOOT_FILENAME, filename)?;
        }
        for (what, addresses) in DhcpLeaseServerType::ALL
            .into_iter()
            .zip(self.servers.borrow().iter())
        {
            let code = match what {
                DhcpLeaseServerType::Dns => SD_DHCP_OPTION_DOMAIN_NAME_SERVER,
                DhcpLeaseServerType::Ntp => SD_DHCP_OPTION_NTP_SERVER,
                DhcpLeaseServerType::Sip => SD_DHCP_OPTION_SIP_SERVER,
                DhcpLeaseServerType::Pop3 => SD_DHCP_OPTION_POP3_SERVER,
                DhcpLeaseServerType::Smtp => SD_DHCP_OPTION_SMTP_SERVER,
                DhcpLeaseServerType::Lpr => SD_DHCP_OPTION_LPR_SERVER,
            };
            message.append_option_addresses(code, addresses)?;
        }
        if let Some(timezone) = &*self.timezone.borrow() {
            message.append_option_string(SD_DHCP_OPTION_TZDB_TIMEZONE, timezone)?;
        }
        if let Some(domain_name) = &*self.domain_name.borrow() {
            message.append_option_string(SD_DHCP_OPTION_DOMAIN_NAME, domain_name)?;
        }
        if self.want_ipv6_only_preferred(req) {
            message.append_option_sec(
                SD_DHCP_OPTION_IPV6_ONLY_PREFERRED,
                self.ipv6_only_preferred_usec.get(),
            )?;
        }
        if let Some(options) = &*self.vendor_options.borrow() {
            message.append_option_sub_tlv(SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION, options)?;
        }
        if let Some(hostname) = req
            .static_lease
            .as_ref()
            .and_then(|lease| lease.hostname.as_deref())
        {
            // We override what the client may have sent, and nobody has to update DNS.
            message.append_option_hostname(DHCP_FQDN_FLAG_O | DHCP_FQDN_FLAG_N, false, hostname)?;
        }

        // What a relay agent has added has to come back to it.
        match req.message.get_option_sub_tlv(
            SD_DHCP_OPTION_RELAY_AGENT_INFORMATION,
            TlvFlags::DHCP4_SUBOPTION,
        ) {
            Ok(info) => {
                message.append_option_sub_tlv(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION, &info)?
            }
            Err(Errno::ENODATA) => {}
            Err(e) => {
                let option = dhcp_option_code_to_string(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION);
                log_dhcp_server_errno!(
                    self,
                    e,
                    "Failed to parse {} option, ignoring",
                    option.unwrap_or("n/a")
                );
            }
        }

        if message_type == DHCP_ACK && req.message_type == DHCP_DISCOVER {
            message.append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)?;
        }
        if let Some(options) = &*self.extra_options.borrow() {
            message.append_option_tlv(options)?;
        }
        Ok(message)
    }

    /// `message_type` is `DHCP_OFFER`, `DHCP_ACK` or `DHCP_NAK`, and is returned for the tests.
    pub(crate) fn send_reply(&self, m: &mut M, req: &DhcpRequest, message_type: u8) -> Result<u8> {
        let message = self.new_reply(req, message_type)?;
        if message.packet_size() > req.max_message_size {
            return Err(Errno::E2BIG);
        }
        self.send_message(m, message_type, &message)?;
        self.log_sent(message_type, &message);
        Ok(message_type)
    }

    fn log_sent(&self, message_type: u8, message: &DhcpMessage) {
        let name = dhcp_message_type_to_string(message_type).unwrap_or("n/a");
        log_dhcp_server!(self, "{} (0x{:x})", name, message.header.xid);
    }

    fn send_forcerenew(&self, m: &mut M, lease: &DhcpServerLease) -> Result {
        let mut message = DhcpMessage::new();
        message.init_header(
            BOOTREPLY,
            random_u32(),
            lease.htype.into(),
            Some(&lease.hw_addr),
        )?;
        message.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, DHCP_FORCERENEW)?;
        message.append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, self.address.get())?;
        self.send_udp(m, lease.address, DHCP_PORT_CLIENT, &message)?;
        self.log_sent(DHCP_FORCERENEW, &message);
        Ok(())
    }

    /// Asks all clients that have a lease to renew it. Tries all of them, and returns the first error.
    pub fn forcerenew(&self, m: &mut M) -> Result {
        let mut ret = Ok(());
        for lease in self.get_bound_leases() {
            ret = ret.and(self.send_forcerenew(m, &lease));
        }
        ret
    }
}
