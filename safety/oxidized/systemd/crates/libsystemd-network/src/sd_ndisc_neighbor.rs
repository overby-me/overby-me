use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::in_addr_util::in6_addr_is_link_local;
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::icmp6_packet::Icmp6Packet;
use crate::ndisc_option::NDiscOptions;
use crate::sd_ndisc::{NDisc, log_ndisc_errno, log_ndisc_synthetic};
use crate::sd_ndisc_protocol::{
    ND_NA_FLAG_OVERRIDE, ND_NA_FLAG_ROUTER, ND_NA_FLAG_SOLICITED, SD_NDISC_OPTION_TARGET_LL_ADDRESS,
};

/// A Neighbor Advertisement.
#[derive(Debug)]
pub struct NDiscNeighbor {
    packet: Rc<Icmp6Packet>,
    flags: u32,
    target_address: Ipv6Addr,
    options: NDiscOptions,
}

impl NDiscNeighbor {
    pub fn parse<M: HasEventLoop + 'static>(
        nd: &NDisc<M>,
        packet: Rc<Icmp6Packet>,
    ) -> Result<Rc<Self>> {
        let Some(&[_, code, _, _, f0, f1, f2, f3, ref target @ ..]) =
            packet.raw_packet.first_chunk::<24>()
        else {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Too small to be a neighbor advertisement, ignoring datagram."
            ));
        };
        if code != 0 {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Received Neighbor Advertisement with non-zero code, ignoring datagram."
            ));
        }
        let flags = u32::from_be_bytes([f0, f1, f2, f3]);
        let target_address = Ipv6Addr::from(*target);

        // RFC 4861 section 4.4: the target is the one of the solicitation, or else the address whose link-layer address has changed.
        // The latter has to be link-local, or null for safety.
        if flags & ND_NA_FLAG_SOLICITED == 0
            && !in6_addr_is_link_local(target_address)
            && !target_address.is_unspecified()
        {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Received ND packet with an invalid target address ({}), ignoring datagram.",
                target_address
            ));
        }

        let options = NDiscOptions::parse(&packet).map_err(|r| {
            log_ndisc_errno!(
                nd,
                r,
                "Failed to parse NDisc options in neighbor advertisement message, ignoring"
            )
        })?;
        Ok(Rc::new(Self {
            packet,
            flags,
            target_address,
            options,
        }))
    }

    pub fn get_sender_address(&self) -> Result<Ipv6Addr> {
        self.packet.get_sender_address()
    }

    /// Falls back to the address of the sender.
    pub fn get_target_address(&self) -> Result<Ipv6Addr> {
        if self.target_address.is_unspecified() {
            self.get_sender_address()
        } else {
            Ok(self.target_address)
        }
    }

    pub fn get_target_mac(&self) -> Result<EtherAddr> {
        self.options.get_mac(SD_NDISC_OPTION_TARGET_LL_ADDRESS)
    }

    /// `ND_NA_FLAG_*`
    pub fn get_flags(&self) -> u32 {
        self.flags
    }

    pub fn is_router(&self) -> bool {
        self.flags & ND_NA_FLAG_ROUTER != 0
    }

    pub fn is_solicited(&self) -> bool {
        self.flags & ND_NA_FLAG_SOLICITED != 0
    }

    pub fn is_override(&self) -> bool {
        self.flags & ND_NA_FLAG_OVERRIDE != 0
    }
}
