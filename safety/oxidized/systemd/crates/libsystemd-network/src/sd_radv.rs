//! Router Advertisements of a router, periodically and as an answer to solicitations.

use std::cell::{Cell, RefCell};
use std::net::{IpAddr, Ipv6Addr};
use std::rc::Rc;

use sd_basic::ether_addr_util::EtherAddr;
use sd_basic::in_addr_util::{
    in_addr_prefix_intersect, in_addr_prefix_to_string, in6_addr_is_link_local,
};
use sd_basic::random_util::random_u64_range;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::time::{MSEC_PER_SEC, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, usec_add};
use sd_basic::{Errno, Result};
use sd_event::{HasEventLoop, SourceId};

use crate::event_util::{
    event_add_io, event_reset_time, event_source_disable_unref, event_source_get_io_fd,
    weak_handler,
};
use crate::icmp6_packet::Icmp6Packet;
use crate::icmp6_util::{IN6_ADDR_ALL_NODES_MULTICAST, icmp6_bind};
use crate::log_interface_prefix_full;
use crate::ndisc_option::{
    NDiscDnssl, NDiscHomeAgent, NDiscOption, NDiscOptions, NDiscPrefix, NDiscPrefix64, NDiscRdnss,
    NDiscRoute, ndisc_send,
};
use crate::network_common::{Ifname, usec_to_u16_sec, usec_to_u32_msec};
use crate::sd_ndisc_protocol::*;
use crate::sd_ndisc_router_solicit::NDiscRouterSolicit;

// RFC 4861 section 6.2.1: MaxRtrAdvInterval "MUST be no less than 4 seconds and no greater than 1800 seconds. Default: 600 seconds".
pub const RADV_MIN_MAX_TIMEOUT_USEC: Usec = 4 * USEC_PER_SEC;
pub const RADV_DEFAULT_MAX_TIMEOUT_USEC: Usec = 600 * USEC_PER_SEC;
// AdvDefaultLifetime "MUST be either zero or between MaxRtrAdvInterval and 9000 seconds. Default: 3 * MaxRtrAdvInterval".
pub const RADV_MIN_ROUTER_LIFETIME_USEC: Usec = RADV_MIN_MAX_TIMEOUT_USEC;
pub const RADV_MAX_ROUTER_LIFETIME_USEC: Usec = 9000 * USEC_PER_SEC;
pub const RADV_DEFAULT_ROUTER_LIFETIME_USEC: Usec = 3 * RADV_DEFAULT_MAX_TIMEOUT_USEC;
/// Of the reachable time and the retransmission timer, which are 32 bits.
pub const RADV_MAX_UINT32_MSEC_USEC: Usec = u32::MAX as Usec * USEC_PER_MSEC;
// draft-ietf-6man-slaac-renum-02 section 4.1.1: AdvPreferredLifetime is max(AdvDefaultLifetime, 3 * MaxRtrAdvInterval).
pub const RADV_DEFAULT_PREFERRED_LIFETIME_USEC: Usec = RADV_DEFAULT_ROUTER_LIFETIME_USEC;
pub const RADV_DEFAULT_VALID_LIFETIME_USEC: Usec = 2 * RADV_DEFAULT_PREFERRED_LIFETIME_USEC;
// RFC 4861 section 10.
const RADV_MAX_INITIAL_RTR_ADVERT_INTERVAL_USEC: Usec = 16 * USEC_PER_SEC;
const RADV_MAX_INITIAL_RTR_ADVERTISEMENTS: u32 = 3;
/// RFC 8781 section 4.1: 3 * MaxRtrAdvInterval.
pub const RADV_PREF64_DEFAULT_LIFETIME_USEC: Usec = 3 * RADV_DEFAULT_MAX_TIMEOUT_USEC;
/// RFC 6275 section 7.4, 18.2 hours.
pub const RADV_HOME_AGENT_MAX_LIFETIME_USEC: Usec = u16::MAX as Usec * USEC_PER_SEC;

macro_rules! log_radv_errno {
    ($radv:expr, $($arg:tt)*) => { $crate::log_interface_prefix_full_errno!("RADV: ", $radv, $($arg)*) };
}
pub(crate) use log_radv_errno;

/// Without the text for the error, which only is the result.
macro_rules! log_radv_synthetic {
    ($radv:expr, $error:expr, $($arg:tt)*) => {{
        $crate::log_interface_prefix_full!("RADV: ", $radv, $($arg)*);
        $error
    }};
}
pub(crate) use log_radv_synthetic;

macro_rules! log_radv {
    ($radv:expr, $($arg:tt)*) => { log_interface_prefix_full!("RADV: ", $radv, $($arg)*) };
}

pub struct Radv<M> {
    ifindex: Cell<i32>,
    ifname: Ifname,
    ipv6ll: Cell<Ipv6Addr>,
    /// Set while an event loop is attached.
    event_priority: Cell<Option<i64>>,
    hop_limit: Cell<u8>,
    flags: Cell<u8>,
    preference: Cell<u8>,
    reachable_usec: Cell<Usec>,
    retransmit_usec: Cell<Usec>,
    lifetime_usec: Cell<Usec>,
    options: RefCell<NDiscOptions>,
    ra_sent: Cell<u32>,
    /// Exists while this is running.
    recv_event_source: Cell<Option<SourceId>>,
    timeout_event_source: Cell<Option<SourceId>>,
    _state: std::marker::PhantomData<fn(&mut M)>,
}

fn router_lifetime_is_valid(lifetime_usec: Usec) -> bool {
    lifetime_usec == 0
        || (RADV_MIN_ROUTER_LIFETIME_USEC..=RADV_MAX_ROUTER_LIFETIME_USEC).contains(&lifetime_usec)
}

impl<M: HasEventLoop + 'static> Radv<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            ifindex: Cell::new(0),
            ifname: Ifname::default(),
            ipv6ll: Cell::new(Ipv6Addr::UNSPECIFIED),
            event_priority: Cell::new(None),
            hop_limit: Cell::new(0),
            flags: Cell::new(0),
            preference: Cell::new(SD_NDISC_PREFERENCE_MEDIUM),
            reachable_usec: Cell::new(0),
            retransmit_usec: Cell::new(0),
            lifetime_usec: Cell::new(RADV_DEFAULT_ROUTER_LIFETIME_USEC),
            options: RefCell::default(),
            ra_sent: Cell::new(0),
            recv_event_source: Cell::new(None),
            timeout_event_source: Cell::new(None),
            _state: std::marker::PhantomData,
        })
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        if self.event_priority.get().is_some() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(Some(priority));
        Ok(())
    }

    pub fn detach_event(&self) {
        self.event_priority.set(None);
    }

    pub fn is_running(&self) -> bool {
        self.recv_event_source.get().is_some()
    }

    /// What the last `sd_radv_unref()` does: ends without the final advertisement that [`Self::stop`] sends.
    pub fn free(&self, m: &mut M) {
        let e = m.event_loop();
        event_source_disable_unref(e, &self.timeout_event_source);
        event_source_disable_unref(e, &self.recv_event_source);
        self.ra_sent.set(0);
    }

    fn send_router_on_stop(&self, m: &mut M) -> Result {
        let time_now = m.event_loop().now(libc::CLOCK_BOOTTIME);
        // The only option is our link-layer address.
        let mut options = NDiscOptions::default();
        if let Ok(mac_addr) = self
            .options
            .borrow()
            .get_mac(SD_NDISC_OPTION_SOURCE_LL_ADDRESS)
        {
            options.set_link_layer_address(SD_NDISC_OPTION_SOURCE_LL_ADDRESS, Some(mac_addr))?;
        }
        let mut adv = [0; 16];
        adv[0] = ND_ROUTER_ADVERT;
        let fd = event_source_get_io_fd(m.event_loop(), &self.recv_event_source)?;
        ndisc_send(fd, IN6_ADDR_ALL_NODES_MULTICAST, &adv, &options, time_now)
    }

    /// To all nodes without a destination.
    fn send_router(&self, m: &mut M, dst: Option<Ipv6Addr>) -> Result {
        let time_now = m.event_loop().now(libc::CLOCK_BOOTTIME);
        // RFC 4191, section 2.2: "If the Router Lifetime is zero, the preference value MUST be set to (00) by the sender".
        let preference = if self.lifetime_usec.get() > 0 {
            self.preference.get() << 3
        } else {
            0
        };
        let mut adv = vec![
            ND_ROUTER_ADVERT,
            0,
            0,
            0,
            self.hop_limit.get(),
            self.flags.get() | preference,
        ];
        adv.extend(usec_to_u16_sec(self.lifetime_usec.get()).to_be_bytes());
        adv.extend(usec_to_u32_msec(self.reachable_usec.get()).to_be_bytes());
        adv.extend(usec_to_u32_msec(self.retransmit_usec.get()).to_be_bytes());
        let fd = event_source_get_io_fd(m.event_loop(), &self.recv_event_source)?;
        ndisc_send(
            fd,
            dst.unwrap_or(IN6_ADDR_ALL_NODES_MULTICAST),
            &adv,
            &self.options.borrow(),
            time_now,
        )
    }

    fn process_packet(self: &Rc<Self>, m: &mut M, packet: Rc<Icmp6Packet>) -> Result {
        if packet.get_type() != Ok(ND_ROUTER_SOLICIT) {
            return Err(log_radv_synthetic!(
                self,
                Errno::EBADMSG,
                "Received ICMP6 packet with unexpected type, ignoring."
            ));
        }
        let rs = NDiscRouterSolicit::parse(self, packet)?;
        let Ok(src) = rs.get_sender_address() else {
            // The null address is allowed. The answer goes to all, so the timer starts over.
            return self.send(m);
        };
        if src == self.ipv6ll.get() {
            // Most likely a misconfiguration. The kernel complains if we send this to ourselves.
            return Err(log_radv_synthetic!(
                self,
                Errno::EADDRINUSE,
                "Received RS from the same interface, ignoring."
            ));
        }
        self.send_router(m, Some(src)).map_err(|r| {
            log_radv_errno!(
                self,
                r,
                "Unable to send solicited Router Advertisement to {}, ignoring",
                src
            )
        })?;
        log_radv!(self, "Sent solicited Router Advertisement to {}.", src);
        Ok(())
    }

    fn recv(self: &Rc<Self>, m: &mut M) -> Result {
        let packet = event_source_get_io_fd(m.event_loop(), &self.recv_event_source)
            .and_then(Icmp6Packet::receive);
        match packet {
            Err(r) => {
                log_radv_errno!(self, r, "Failed to receive ICMPv6 packet, ignoring");
            }
            Ok(packet) if packet.ifindex != self.ifindex.get() => log_radv!(
                self,
                "Received an ICMPv6 packet on interface {}, expected {}, ignoring.",
                packet.ifindex,
                self.ifindex.get()
            ),
            Ok(packet) => {
                // Errors have been logged.
                let _ = self.process_packet(m, packet);
            }
        }
        Ok(())
    }

    /// Sends an advertisement to all nodes, now and again after some time.
    pub fn send(self: &Rc<Self>, m: &mut M) -> Result {
        let priority = self
            .event_priority
            .get()
            .filter(|_| self.is_running())
            .ok_or(Errno::EINVAL)?;
        let time_now = m.event_loop().now(libc::CLOCK_BOOTTIME);

        let r = self.send_router(m, None);
        match r {
            // This can pass, e.g. ENOBUFS while a bond is still selecting an aggregator, or ENETDOWN when the link bounces.
            Err(r) => {
                log_radv_errno!(
                    self,
                    r,
                    "Unable to send Router Advertisement, will retry later"
                );
            }
            Ok(()) => self.ra_sent.set(self.ra_sent.get().saturating_add(1)),
        }

        // RFC 4861, section 6.2.4.
        let mut max_timeout = if self.ra_sent.get() <= RADV_MAX_INITIAL_RTR_ADVERTISEMENTS {
            RADV_MAX_INITIAL_RTR_ADVERT_INTERVAL_USEC
        } else {
            RADV_DEFAULT_MAX_TIMEOUT_USEC
        };
        // The interval must not be longer than the lifetime, which is at least 4 seconds, see RFC 4861, section 6.2.1.
        if self.lifetime_usec.get() > 0 {
            max_timeout = max_timeout.min(self.lifetime_usec.get());
        }
        let min_timeout = if max_timeout >= 9 * USEC_PER_SEC {
            max_timeout / 3
        } else {
            max_timeout * 3 / 4
        };
        let timeout = min_timeout + random_u64_range(max_timeout - min_timeout);
        if r.is_ok() {
            log_radv!(
                self,
                "Sent unsolicited Router Advertisement. Next advertisement will be in {}.",
                format_timespan(timeout, USEC_PER_SEC)
            );
        } else {
            log_radv!(
                self,
                "Next Router Advertisement attempt in {}.",
                format_timespan(timeout, USEC_PER_SEC)
            );
        }
        // This is a millisecond, as in upstream.
        const ACCURACY_USEC: Usec = MSEC_PER_SEC;
        self.reset_timer(m, usec_add(time_now, timeout), ACCURACY_USEC, priority)
    }

    fn timeout(self: &Rc<Self>, m: &mut M) -> Result {
        if self.send(m).is_err() {
            self.stop(m);
        }
        Ok(())
    }

    fn reset_timer(
        self: &Rc<Self>,
        m: &mut M,
        usec: Usec,
        accuracy: Usec,
        priority: i64,
    ) -> Result {
        event_reset_time(
            m.event_loop(),
            &self.timeout_event_source,
            libc::CLOCK_BOOTTIME,
            usec,
            accuracy,
            weak_handler(self, Self::timeout),
            priority,
            "radv-timeout",
        )
        .map(drop)
    }

    /// Tells all nodes first that this is no default router any longer.
    pub fn stop(&self, m: &mut M) {
        if !self.is_running() {
            return;
        }
        log_radv!(self, "Stopping IPv6 Router Advertisement daemon");
        // RFC 4861, section 6.2.5: "the router SHOULD transmit one or more [...] final multicast Router Advertisements on the
        // interface with a Router Lifetime field of zero".
        if let Err(r) = self.send_router_on_stop(m) {
            log_radv_errno!(
                self,
                r,
                "Unable to send last Router Advertisement with router lifetime set to zero, ignoring"
            );
        }
        self.free(m);
    }

    pub fn start(self: &Rc<Self>, m: &mut M) -> Result {
        let priority = self.event_priority.get().ok_or(Errno::EINVAL)?;
        if self.ifindex.get() <= 0 {
            return Err(Errno::EINVAL);
        }
        if self.is_running() {
            return Ok(());
        }
        let fd = icmp6_bind(self.ifindex.get(), /* is_router= */ true)?;
        event_add_io(
            m.event_loop(),
            &self.recv_event_source,
            fd,
            weak_handler(self, Self::recv),
            priority,
            "radv-receive-message",
        )?;
        self.reset_timer(m, 0, 0, priority)
            .inspect_err(|_| self.free(m))?;
        log_radv!(self, "Started IPv6 Router Advertisement daemon");
        Ok(())
    }

    pub fn set_ifindex(&self, ifindex: i32) -> Result {
        if self.is_running() {
            return Err(Errno::EBUSY);
        }
        if ifindex <= 0 {
            return Err(Errno::EINVAL);
        }
        self.ifindex.set(ifindex);
        Ok(())
    }

    pub fn set_ifname(&self, ifname: &str) -> Result {
        if !ifname_valid_full(ifname, IfnameValidFlags::ALTERNATIVE) {
            return Err(Errno::EINVAL);
        }
        self.ifname.set(Some(ifname.into()));
        Ok(())
    }

    /// `sd_radv_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    /// Our own address, whose messages are ignored.
    pub fn set_link_local_address(&self, addr: Option<Ipv6Addr>) -> Result {
        if addr.is_some_and(|a| !in6_addr_is_link_local(a)) {
            return Err(Errno::EINVAL);
        }
        self.ipv6ll.set(addr.unwrap_or(Ipv6Addr::UNSPECIFIED));
        Ok(())
    }

    pub fn set_hop_limit(&self, hop_limit: u8) {
        self.hop_limit.set(hop_limit);
    }

    pub fn set_reachable_time(&self, usec: Usec) {
        self.reachable_usec.set(usec);
    }

    pub fn set_retransmit(&self, usec: Usec) {
        self.retransmit_usec.set(usec);
    }

    pub fn set_router_lifetime(&self, usec: Usec) -> Result {
        if !router_lifetime_is_valid(usec) {
            return Err(Errno::EINVAL);
        }
        self.lifetime_usec.set(usec);
        Ok(())
    }

    fn set_flag(&self, flag: u8, b: bool) {
        self.flags.set(if b {
            self.flags.get() | flag
        } else {
            self.flags.get() & !flag
        });
    }

    pub fn set_managed_information(&self, b: bool) {
        self.set_flag(ND_RA_FLAG_MANAGED, b);
    }

    pub fn set_other_information(&self, b: bool) {
        self.set_flag(ND_RA_FLAG_OTHER, b);
    }

    /// `SD_NDISC_PREFERENCE_*`
    pub fn set_preference(&self, preference: u8) -> Result {
        if !matches!(
            preference,
            SD_NDISC_PREFERENCE_LOW | SD_NDISC_PREFERENCE_MEDIUM | SD_NDISC_PREFERENCE_HIGH
        ) {
            return Err(Errno::EINVAL);
        }
        self.preference.set(preference);
        Ok(())
    }

    pub fn set_mac(&self, mac_addr: Option<EtherAddr>) -> Result {
        self.options
            .borrow_mut()
            .set_link_layer_address(SD_NDISC_OPTION_SOURCE_LL_ADDRESS, mac_addr)
    }

    pub fn unset_mac(&self) {
        self.options
            .borrow_mut()
            .remove_by_type(SD_NDISC_OPTION_SOURCE_LL_ADDRESS);
    }

    /// Replaces the same prefix. `EEXIST` if it overlaps with one of another length.
    pub fn add_prefix(&self, prefix: NDiscPrefix) -> Result {
        let mut options = self.options.borrow_mut();
        for option in options.iter() {
            let NDiscOption::Prefix(p) = option else {
                continue;
            };
            let (a, b) = (IpAddr::V6(p.address), IpAddr::V6(prefix.address));
            if !in_addr_prefix_intersect(a, p.prefixlen.into(), b, prefix.prefixlen.into()) {
                continue;
            }
            if p.prefixlen == prefix.prefixlen {
                break;
            }
            return Err(log_radv_synthetic!(
                self,
                Errno::EEXIST,
                "IPv6 prefix {} conflicts with {}, ignoring.",
                in_addr_prefix_to_string(b, prefix.prefixlen.into()),
                in_addr_prefix_to_string(a, p.prefixlen.into())
            ));
        }
        options.set_prefix(prefix)
    }

    pub fn remove_prefix(&self, prefix: Ipv6Addr, prefixlen: u8) {
        self.options.borrow_mut().remove_prefix(prefix, prefixlen);
    }

    pub fn set_mtu(&self, mtu: u32) -> Result {
        self.options.borrow_mut().set_mtu(mtu)
    }

    pub fn unset_mtu(&self) {
        self.options
            .borrow_mut()
            .remove_by_type(SD_NDISC_OPTION_MTU);
    }

    pub fn set_home_agent(&self, preference: u16, lifetime: Usec, valid_until: Usec) -> Result {
        self.set_flag(ND_RA_FLAG_HOME_AGENT, true);
        self.options.borrow_mut().set_home_agent(NDiscHomeAgent {
            preference,
            lifetime,
            valid_until,
        })
    }

    pub fn unset_home_agent(&self) {
        self.set_flag(ND_RA_FLAG_HOME_AGENT, false);
        self.options
            .borrow_mut()
            .remove_by_type(SD_NDISC_OPTION_HOME_AGENT);
    }

    pub fn add_route(&self, route: NDiscRoute) -> Result {
        self.options.borrow_mut().set_route(route)
    }

    pub fn remove_route(&self, prefix: Ipv6Addr, prefixlen: u8) {
        self.options.borrow_mut().remove_route(prefix, prefixlen);
    }

    pub fn add_rdnss(&self, dns: &[Ipv6Addr], lifetime: Usec, valid_until: Usec) -> Result {
        self.options.borrow_mut().set_rdnss(NDiscRdnss {
            addresses: dns.to_vec(),
            lifetime,
            valid_until,
        })
    }

    pub fn clear_rdnss(&self) {
        self.options
            .borrow_mut()
            .remove_by_type(SD_NDISC_OPTION_RDNSS);
    }

    pub fn add_dnssl(&self, domains: &[String], lifetime: Usec, valid_until: Usec) -> Result {
        self.options.borrow_mut().set_dnssl(NDiscDnssl {
            domains: domains.to_vec(),
            lifetime,
            valid_until,
        })
    }

    pub fn clear_dnssl(&self) {
        self.options
            .borrow_mut()
            .remove_by_type(SD_NDISC_OPTION_DNSSL);
    }

    pub fn set_captive_portal(&self, portal: &str) -> Result {
        self.options.borrow_mut().set_captive_portal(portal)
    }

    pub fn unset_captive_portal(&self) {
        self.options
            .borrow_mut()
            .remove_by_type(SD_NDISC_OPTION_CAPTIVE_PORTAL);
    }

    pub fn add_prefix64(&self, prefix64: NDiscPrefix64) -> Result {
        self.options.borrow_mut().set_prefix64(prefix64)
    }

    pub fn remove_prefix64(&self, prefix: Ipv6Addr, prefixlen: u8) {
        self.options.borrow_mut().remove_prefix64(prefix, prefixlen);
    }
}
