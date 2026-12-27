use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::in_addr_util::in6_addr_is_link_local;
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::icmp6_packet::Icmp6Packet;
use crate::ndisc_option::{Ip6Header, NDiscOption, NDiscOptions};
use crate::sd_ndisc::{NDisc, log_ndisc_errno, log_ndisc_synthetic};
use crate::sd_ndisc_protocol::{
    SD_NDISC_OPTION_REDIRECTED_HEADER, SD_NDISC_OPTION_TARGET_LL_ADDRESS,
};

#[derive(Debug)]
pub struct NDiscRedirect {
    packet: Rc<Icmp6Packet>,
    target_address: Ipv6Addr,
    destination_address: Ipv6Addr,
    options: NDiscOptions,
}

impl NDiscRedirect {
    pub fn parse<M: HasEventLoop + 'static>(
        nd: &NDisc<M>,
        packet: Rc<Icmp6Packet>,
    ) -> Result<Rc<Self>> {
        let address_at = |offset: usize| {
            packet
                .raw_packet
                .get(offset..)
                .and_then(|p| p.first_chunk::<16>())
                .map(|a| Ipv6Addr::from(*a))
        };
        let (Some(target_address), Some(destination_address)) = (address_at(8), address_at(24))
        else {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Too small to be a redirect message, ignoring."
            ));
        };
        if packet.raw_packet[1] != 0 {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Received Redirect message with non-zero code, ignoring datagram."
            ));
        }

        // RFC 4861 section 8.1: "The ICMP Destination Address field in the redirect message does not contain a multicast address."
        if destination_address.is_unspecified() || destination_address.is_multicast() {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Received Redirect message with an invalid destination address, ignoring datagram."
            ));
        }
        // The target is either a router, or the destination if that is on the link.
        if !in6_addr_is_link_local(target_address) && target_address != destination_address {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Received Redirect message with an invalid target address, ignoring datagram."
            ));
        }

        let options = NDiscOptions::parse(&packet).map_err(|r| {
            log_ndisc_errno!(
                nd,
                r,
                "Failed to parse NDisc options in Redirect message, ignoring datagram"
            )
        })?;
        Ok(Rc::new(Self {
            packet,
            target_address,
            destination_address,
            options,
        }))
    }

    pub fn set_sender_address(&self, addr: Option<Ipv6Addr>) {
        self.packet.set_sender_address(addr);
    }

    pub fn get_sender_address(&self) -> Result<Ipv6Addr> {
        self.packet.get_sender_address()
    }

    /// Never null, that would not have been accepted.
    pub fn get_target_address(&self) -> Ipv6Addr {
        self.target_address
    }

    /// Never null.
    pub fn get_destination_address(&self) -> Ipv6Addr {
        self.destination_address
    }

    pub fn get_target_mac(&self) -> Result<EtherAddr> {
        self.options.get_mac(SD_NDISC_OPTION_TARGET_LL_ADDRESS)
    }

    pub fn get_redirected_header(&self) -> Result<Ip6Header> {
        match self.options.get_by_type(SD_NDISC_OPTION_REDIRECTED_HEADER) {
            Some(NDiscOption::RedirectedHeader(hdr)) => Ok(*hdr),
            _ => Err(Errno::ENODATA),
        }
    }
}
