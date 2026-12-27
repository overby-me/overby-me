use std::cell::Cell;
use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::time::Usec;
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::icmp6_packet::Icmp6Packet;
use crate::ndisc_option::{
    NDiscDnr, NDiscDnssl, NDiscOption, NDiscOptions, NDiscPrefix, NDiscPrefix64, NDiscRdnss,
    NDiscRoute, ndisc_option_parse,
};
use crate::network_common::{time_span_to_stamp, u16_sec_to_usec, u32_msec_to_usec};
use crate::sd_dns_resolver::DnsResolver;
use crate::sd_ndisc::{NDisc, log_ndisc_errno, log_ndisc_synthetic};
use crate::sd_ndisc_protocol::*;

/// A Router Advertisement.
///
/// The functions named `option_*`, `prefix_*`, `route_*`, `rdnss_*`, `dnssl_*`, `prefix64_*` and `encrypted_dns_*` are about the
/// current option, as chosen by [`Self::option_rewind`] and [`Self::option_next`]. They fail with `ENODATA` if there is none, and with
/// `EMEDIUMTYPE` if it is of another type.
#[derive(Debug)]
pub struct NDiscRouter {
    packet: Rc<Icmp6Packet>,
    hop_limit: u8,
    flags: u8,
    preference: u8,
    lifetime: Usec,
    reachable_time: Usec,
    retransmission_time: Usec,
    options: NDiscOptions,
    /// The number of options up to the current one, 0 before the first.
    iterator: Cell<usize>,
}

impl NDiscRouter {
    pub fn parse<M: HasEventLoop + 'static>(
        nd: &NDisc<M>,
        packet: Rc<Icmp6Packet>,
    ) -> Result<Rc<Self>> {
        let Some(
            &[
                _,
                code,
                _,
                _,
                hop_limit,
                flags,
                l0,
                l1,
                r0,
                r1,
                r2,
                r3,
                t0,
                t1,
                t2,
                t3,
            ],
        ) = packet.raw_packet.first_chunk::<16>()
        else {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Too small to be a router advertisement, ignoring."
            ));
        };
        if code != 0 {
            return Err(log_ndisc_synthetic!(
                nd,
                Errno::EBADMSG,
                "Received Router Advertisement with non-zero code, ignoring."
            ));
        }
        // RFC 4191 section 2.2: "If the Reserved (10) value is received, the receiver MUST treat the value as if it were (00)."
        let preference = match (flags >> 3) & 3 {
            SD_NDISC_PREFERENCE_RESERVED => SD_NDISC_PREFERENCE_MEDIUM,
            p => p,
        };
        let options = NDiscOptions::parse(&packet).map_err(|r| {
            log_ndisc_errno!(
                nd,
                r,
                "Failed to parse NDisc options in router advertisement message, ignoring"
            )
        })?;
        Ok(Rc::new(Self {
            packet,
            hop_limit,
            flags,
            preference,
            lifetime: u16_sec_to_usec(u16::from_be_bytes([l0, l1]), false),
            reachable_time: u32_msec_to_usec(u32::from_be_bytes([r0, r1, r2, r3]), false),
            retransmission_time: u32_msec_to_usec(u32::from_be_bytes([t0, t1, t2, t3]), false),
            options,
            iterator: Cell::new(0),
        }))
    }

    pub fn set_sender_address(&self, addr: Option<Ipv6Addr>) {
        self.packet.set_sender_address(addr);
    }

    pub fn get_sender_address(&self) -> Result<Ipv6Addr> {
        self.packet.get_sender_address()
    }

    pub fn get_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.packet.get_timestamp(clock)
    }

    /// When a lifetime in this message ends. 0 stays 0.
    fn stamp(&self, span: Usec, clock: libc::clockid_t) -> Result<Usec> {
        Ok(time_span_to_stamp(span, self.get_timestamp(clock)?))
    }

    pub fn get_hop_limit(&self) -> u8 {
        self.hop_limit
    }

    pub fn get_reachable_time(&self) -> Usec {
        self.reachable_time
    }

    pub fn get_retransmission_time(&self) -> Usec {
        self.retransmission_time
    }

    /// `ND_RA_FLAG_*` in the first 8 bits, and what a flags extension option has above them.
    pub fn get_flags(&self) -> u64 {
        let extended = match self.options.get_by_type(SD_NDISC_OPTION_FLAGS_EXTENSION) {
            Some(NDiscOption::FlagsExtension(flags)) => *flags,
            _ => 0,
        };
        u64::from(self.flags) | extended
    }

    /// 0 if it is no default router, or no longer.
    pub fn get_lifetime(&self) -> Usec {
        self.lifetime
    }

    pub fn get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.lifetime, clock)
    }

    /// `SD_NDISC_PREFERENCE_*`, but not the reserved one.
    pub fn get_preference(&self) -> u8 {
        self.preference
    }

    pub fn get_sender_mac(&self) -> Result<EtherAddr> {
        self.options.get_mac(SD_NDISC_OPTION_SOURCE_LL_ADDRESS)
    }

    pub fn get_mtu(&self) -> Result<u32> {
        match self.options.get_by_type(SD_NDISC_OPTION_MTU) {
            Some(NDiscOption::Mtu(mtu)) => Ok(*mtu),
            _ => Err(Errno::ENODATA),
        }
    }

    pub fn get_captive_portal(&self) -> Result<&str> {
        match self.options.get_by_type(SD_NDISC_OPTION_CAPTIVE_PORTAL) {
            Some(NDiscOption::CaptivePortal(portal)) => Ok(portal),
            _ => Err(Errno::ENODATA),
        }
    }

    /// Goes to the first option. Returns whether there is one.
    pub fn option_rewind(&self) -> bool {
        self.iterator.set(0);
        self.option_next()
    }

    pub fn option_next(&self) -> bool {
        let n = self.iterator.get();
        if n > self.options.len() {
            return false;
        }
        self.iterator.set(n + 1);
        n < self.options.len()
    }

    fn current_option(&self) -> Result<(usize, &NDiscOption)> {
        self.iterator
            .get()
            .checked_sub(1)
            .and_then(|i| self.options.get(i))
            .ok_or(Errno::ENODATA)
    }

    pub fn option_get_type(&self) -> Result<u8> {
        self.current_option().map(|(_, o)| o.option_type())
    }

    pub fn option_is_type(&self, option_type: u8) -> Result<bool> {
        self.option_get_type().map(|t| t == option_type)
    }

    /// With the header.
    pub fn option_get_raw(&self) -> Result<&[u8]> {
        ndisc_option_parse(&self.packet, self.current_option()?.0)
    }

    fn prefix(&self) -> Result<&NDiscPrefix> {
        match self.current_option()?.1 {
            NDiscOption::Prefix(p) => Ok(p),
            _ => Err(Errno::EMEDIUMTYPE),
        }
    }

    /// `ND_OPT_PI_FLAG_*`
    pub fn prefix_get_flags(&self) -> Result<u8> {
        self.prefix().map(|p| p.flags)
    }

    pub fn prefix_get_prefixlen(&self) -> Result<u8> {
        self.prefix().map(|p| p.prefixlen)
    }

    pub fn prefix_get_address(&self) -> Result<Ipv6Addr> {
        self.prefix().map(|p| p.address)
    }

    pub fn prefix_get_valid_lifetime(&self) -> Result<Usec> {
        self.prefix().map(|p| p.valid_lifetime)
    }

    pub fn prefix_get_valid_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.prefix_get_valid_lifetime()?, clock)
    }

    pub fn prefix_get_preferred_lifetime(&self) -> Result<Usec> {
        self.prefix().map(|p| p.preferred_lifetime)
    }

    pub fn prefix_get_preferred_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.prefix_get_preferred_lifetime()?, clock)
    }

    fn route(&self) -> Result<&NDiscRoute> {
        match self.current_option()?.1 {
            NDiscOption::Route(r) => Ok(r),
            _ => Err(Errno::EMEDIUMTYPE),
        }
    }

    pub fn route_get_preference(&self) -> Result<u8> {
        self.route().map(|r| r.preference)
    }

    pub fn route_get_prefixlen(&self) -> Result<u8> {
        self.route().map(|r| r.prefixlen)
    }

    pub fn route_get_address(&self) -> Result<Ipv6Addr> {
        self.route().map(|r| r.address)
    }

    pub fn route_get_lifetime(&self) -> Result<Usec> {
        self.route().map(|r| r.lifetime)
    }

    pub fn route_get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.route_get_lifetime()?, clock)
    }

    fn rdnss(&self) -> Result<&NDiscRdnss> {
        match self.current_option()?.1 {
            NDiscOption::Rdnss(r) => Ok(r),
            _ => Err(Errno::EMEDIUMTYPE),
        }
    }

    /// At least one.
    pub fn rdnss_get_addresses(&self) -> Result<&[Ipv6Addr]> {
        self.rdnss().map(|r| r.addresses.as_slice())
    }

    pub fn rdnss_get_lifetime(&self) -> Result<Usec> {
        self.rdnss().map(|r| r.lifetime)
    }

    pub fn rdnss_get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.rdnss_get_lifetime()?, clock)
    }

    fn dnssl(&self) -> Result<&NDiscDnssl> {
        match self.current_option()?.1 {
            NDiscOption::Dnssl(d) => Ok(d),
            _ => Err(Errno::EMEDIUMTYPE),
        }
    }

    pub fn dnssl_get_domains(&self) -> Result<&[String]> {
        self.dnssl().map(|d| d.domains.as_slice())
    }

    pub fn dnssl_get_lifetime(&self) -> Result<Usec> {
        self.dnssl().map(|d| d.lifetime)
    }

    pub fn dnssl_get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.dnssl_get_lifetime()?, clock)
    }

    fn prefix64(&self) -> Result<&NDiscPrefix64> {
        match self.current_option()?.1 {
            NDiscOption::Prefix64(p) => Ok(p),
            _ => Err(Errno::EMEDIUMTYPE),
        }
    }

    pub fn prefix64_get_prefixlen(&self) -> Result<u8> {
        self.prefix64().map(|p| p.prefixlen)
    }

    pub fn prefix64_get_prefix(&self) -> Result<Ipv6Addr> {
        self.prefix64().map(|p| p.prefix)
    }

    pub fn prefix64_get_lifetime(&self) -> Result<Usec> {
        self.prefix64().map(|p| p.lifetime)
    }

    pub fn prefix64_get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.prefix64_get_lifetime()?, clock)
    }

    fn encrypted_dns(&self) -> Result<&NDiscDnr> {
        match self.current_option()?.1 {
            NDiscOption::EncryptedDns(d) => Ok(d),
            _ => Err(Errno::EMEDIUMTYPE),
        }
    }

    pub fn encrypted_dns_get_resolver(&self) -> Result<&DnsResolver> {
        self.encrypted_dns().map(|d| &d.resolver)
    }

    pub fn encrypted_dns_get_lifetime(&self) -> Result<Usec> {
        self.encrypted_dns().map(|d| d.lifetime)
    }

    pub fn encrypted_dns_get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        self.stamp(self.encrypted_dns_get_lifetime()?, clock)
    }
}

/// The known ones, separated by commas. `None` if there are none.
pub fn ndisc_router_flags_to_string(flags: u64) -> Option<String> {
    let known = [
        (ND_RA_FLAG_MANAGED, "managed"),
        (ND_RA_FLAG_OTHER, "other"),
        (ND_RA_FLAG_HOME_AGENT, "home-agent"),
    ];
    let names: Vec<&str> = known
        .iter()
        .filter(|(flag, _)| flags & u64::from(*flag) != 0)
        .map(|(_, name)| *name)
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

pub fn ndisc_router_preference_to_string(preference: u8) -> Option<&'static str> {
    match preference {
        SD_NDISC_PREFERENCE_LOW => Some("low"),
        SD_NDISC_PREFERENCE_MEDIUM => Some("medium"),
        SD_NDISC_PREFERENCE_HIGH => Some("high"),
        SD_NDISC_PREFERENCE_RESERVED => Some("reserved"),
        _ => None,
    }
}
