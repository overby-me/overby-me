use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::icmp6_packet::{ICMP6_HEADER_SIZE, Icmp6Packet};
use crate::ndisc_option::NDiscOptions;
use crate::sd_ndisc_protocol::SD_NDISC_OPTION_SOURCE_LL_ADDRESS;
use crate::sd_radv::{Radv, log_radv_errno, log_radv_synthetic};

#[derive(Debug)]
pub struct NDiscRouterSolicit {
    packet: Rc<Icmp6Packet>,
    options: NDiscOptions,
}

impl NDiscRouterSolicit {
    pub fn parse<M: HasEventLoop + 'static>(ra: &Radv<M>, packet: Rc<Icmp6Packet>) -> Result<Self> {
        if packet.raw_packet.len() < ICMP6_HEADER_SIZE {
            return Err(log_radv_synthetic!(
                ra,
                Errno::EBADMSG,
                "Too small to be a router solicit, ignoring."
            ));
        }
        let options = NDiscOptions::parse(&packet).map_err(|r| {
            log_radv_errno!(
                ra,
                r,
                "Failed to parse NDisc options in router solicit, ignoring datagram"
            )
        })?;
        let rs = Self { packet, options };
        // RFC 4861 section 4.1: the option "MUST NOT be included if the Source Address is the unspecified address."
        if rs.get_sender_mac().is_ok() && rs.get_sender_address() == Err(Errno::ENODATA) {
            return Err(log_radv_synthetic!(
                ra,
                Errno::EBADMSG,
                "Router Solicitation message from null address unexpectedly contains source link-layer address option, ignoring datagaram."
            ));
        }
        Ok(rs)
    }

    /// `ENODATA` for the null address, which is allowed.
    pub fn get_sender_address(&self) -> Result<Ipv6Addr> {
        self.packet.get_sender_address()
    }

    pub fn get_sender_mac(&self) -> Result<EtherAddr> {
        self.options.get_mac(SD_NDISC_OPTION_SOURCE_LL_ADDRESS)
    }
}
