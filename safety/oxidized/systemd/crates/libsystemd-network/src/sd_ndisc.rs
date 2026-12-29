//! Router discovery of a host: sends Router Solicitations until there is an answer, and receives advertisements and redirects.

use std::cell::{Cell, RefCell};
use std::net::Ipv6Addr;
use std::os::fd::AsFd;
use std::rc::Rc;

use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr};
use sd_basic::in_addr_util::in6_addr_is_link_local;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::random_util::random_u64;
use sd_basic::socket_util::{IfnameValidFlags, fd_increase_rxbuf, ifname_valid_full};
use sd_basic::string_util::yes_no;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan};
use sd_basic::{Errno, Result};
use sd_event::{HasEventLoop, SourceId};

use crate::event_util::{
    event_add_io, event_reset_time, event_reset_time_relative, event_source_disable,
    event_source_disable_unref, event_source_get_io_fd, weak_handler,
};
use crate::icmp6_packet::Icmp6Packet;
use crate::icmp6_util::{IN6_ADDR_ALL_ROUTERS_MULTICAST, icmp6_bind};
use crate::log_interface_prefix_full;
use crate::ndisc_option::{NDiscOptions, ndisc_send};
use crate::network_common::Ifname;
use crate::sd_ndisc_neighbor::NDiscNeighbor;
use crate::sd_ndisc_protocol::{
    ND_NEIGHBOR_ADVERT, ND_REDIRECT, ND_ROUTER_ADVERT, ND_ROUTER_SOLICIT,
    SD_NDISC_OPTION_SOURCE_LL_ADDRESS,
};
use crate::sd_ndisc_redirect::NDiscRedirect;
use crate::sd_ndisc_router::{
    NDiscRouter, ndisc_router_flags_to_string, ndisc_router_preference_to_string,
};

pub(crate) const NDISC_ROUTER_SOLICITATION_INTERVAL: Usec = 4 * USEC_PER_SEC;
pub(crate) const NDISC_MAX_ROUTER_SOLICITATION_INTERVAL: Usec = 3600 * USEC_PER_SEC;
const NDISC_MAX_ROUTER_SOLICITATIONS: Usec = 3;
const RCVBUF_SIZE: usize = 4 * 1024 * 1024;
const NDISC_TIMEOUT_NO_RA_USEC: Usec =
    NDISC_ROUTER_SOLICITATION_INTERVAL * NDISC_MAX_ROUTER_SOLICITATIONS;

macro_rules! log_ndisc_errno {
    ($ndisc:expr, $($arg:tt)*) => { $crate::log_interface_prefix_full_errno!("NDISC: ", $ndisc, $($arg)*) };
}
pub(crate) use log_ndisc_errno;

/// Without the text for the error, which only is the result.
macro_rules! log_ndisc_synthetic {
    ($ndisc:expr, $error:expr, $($arg:tt)*) => {{
        $crate::log_interface_prefix_full!("NDISC: ", $ndisc, $($arg)*);
        $error
    }};
}
pub(crate) use log_ndisc_synthetic;

macro_rules! log_ndisc {
    ($ndisc:expr, $($arg:tt)*) => { log_interface_prefix_full!("NDISC: ", $ndisc, $($arg)*) };
}

#[derive(Clone, Debug)]
pub enum NDiscEvent {
    /// No Router Advertisement came in time.
    Timeout,
    Router(Rc<NDiscRouter>),
    Neighbor(Rc<NDiscNeighbor>),
    Redirect(Rc<NDiscRedirect>),
}

impl NDiscEvent {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Router(_) => "router",
            Self::Neighbor(_) => "neighbor",
            Self::Redirect(_) => "redirect",
        }
    }
}

pub type NDiscCallback<M> = Rc<dyn Fn(&mut M, &Rc<NDisc<M>>, NDiscEvent)>;

pub struct NDisc<M> {
    ifindex: Cell<i32>,
    ifname: Ifname,
    /// Set while an event loop is attached.
    event_priority: Cell<Option<i64>>,
    link_local_addr: Cell<Ipv6Addr>,
    mac_addr: Cell<EtherAddr>,
    /// Exists while this is running.
    recv_event_source: Cell<Option<SourceId>>,
    pub(crate) timeout_event_source: Cell<Option<SourceId>>,
    timeout_no_ra: Cell<Option<SourceId>>,
    /// 0 until the first solicitation is sent.
    pub(crate) retransmit_time: Cell<Usec>,
    callback: RefCell<Option<NDiscCallback<M>>>,
}

/// Random within 10% of the value.
fn ndisc_timeout_compute_random(val: Usec) -> Usec {
    val - val / 10 + (random_u64() % (2 * USEC_PER_SEC)) * val / 10 / USEC_PER_SEC
}

impl<M: HasEventLoop + 'static> NDisc<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            ifindex: Cell::new(0),
            ifname: Ifname::default(),
            event_priority: Cell::new(None),
            link_local_addr: Cell::new(Ipv6Addr::UNSPECIFIED),
            mac_addr: Cell::new(ETHER_ADDR_NULL),
            recv_event_source: Cell::new(None),
            timeout_event_source: Cell::new(None),
            timeout_no_ra: Cell::new(None),
            retransmit_time: Cell::new(0),
            callback: RefCell::new(None),
        })
    }

    fn invoke_callback(self: &Rc<Self>, m: &mut M, event: NDiscEvent) {
        let Some(callback) = self.callback.borrow().clone() else {
            log_ndisc!(self, "Received '{}' event.", event.as_str());
            return;
        };
        log_ndisc!(self, "Invoking callback for '{}' event.", event.as_str());
        callback(m, self, event);
    }

    pub fn is_running(&self) -> bool {
        self.recv_event_source.get().is_some()
    }

    pub fn set_callback(&self, callback: Option<NDiscCallback<M>>) {
        *self.callback.borrow_mut() = callback;
    }

    pub fn set_ifindex(&self, ifindex: i32) -> Result {
        if ifindex <= 0 {
            return Err(Errno::EINVAL);
        }
        if self.is_running() {
            return Err(Errno::EBUSY);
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

    /// `sd_ndisc_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    /// Our own address, whose messages are ignored.
    pub fn set_link_local_address(&self, addr: Option<Ipv6Addr>) -> Result {
        if addr.is_some_and(|a| !in6_addr_is_link_local(a)) {
            return Err(Errno::EINVAL);
        }
        self.link_local_addr
            .set(addr.unwrap_or(Ipv6Addr::UNSPECIFIED));
        Ok(())
    }

    /// The address to tell routers.
    pub fn set_mac(&self, mac_addr: Option<EtherAddr>) {
        self.mac_addr.set(mac_addr.unwrap_or(ETHER_ADDR_NULL));
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        if self.is_running() || self.event_priority.get().is_some() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(Some(priority));
        Ok(())
    }

    pub fn detach_event(&self) -> Result {
        if self.is_running() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(None);
        Ok(())
    }

    fn reset(&self, m: &mut M) {
        let e = m.event_loop();
        event_source_disable_unref(e, &self.timeout_event_source);
        event_source_disable_unref(e, &self.timeout_no_ra);
        self.retransmit_time.set(0);
        event_source_disable_unref(e, &self.recv_event_source);
    }

    fn handle_router(self: &Rc<Self>, m: &mut M, packet: Rc<Icmp6Packet>) -> Result {
        let rt = NDiscRouter::parse(self, packet)?;

        // Solicitations go on until one was sent and a router answered.
        if self.retransmit_time.get() > 0 && rt.get_lifetime() > 0 {
            event_source_disable(m.event_loop(), &self.timeout_event_source);
        }
        event_source_disable(m.event_loop(), &self.timeout_no_ra);

        if log_enabled(LOG_DEBUG) {
            let flags = rt.get_flags();
            log_ndisc!(
                self,
                "Received Router Advertisement from {}: flags=0x{:0width$x}({}), preference={}, lifetime={}",
                rt.get_sender_address()?,
                flags,
                ndisc_router_flags_to_string(flags)
                    .as_deref()
                    .unwrap_or("none"),
                ndisc_router_preference_to_string(rt.get_preference()).unwrap_or("n/a"),
                format_timespan(rt.get_lifetime(), USEC_PER_SEC),
                // Without so many zeroes if there is no extension.
                width = if flags & 0x00ff_ffff_ffff_ff00 != 0 {
                    14
                } else {
                    2
                }
            );
        }
        self.invoke_callback(m, NDiscEvent::Router(rt));
        Ok(())
    }

    fn handle_neighbor(self: &Rc<Self>, m: &mut M, packet: Rc<Icmp6Packet>) -> Result {
        let na = NDiscNeighbor::parse(self, packet)?;
        log_ndisc!(
            self,
            "Received Neighbor Advertisement from {}: Router={}, Solicited={}, Override={}",
            na.get_sender_address()?,
            yes_no(na.is_router()),
            yes_no(na.is_solicited()),
            yes_no(na.is_override())
        );
        self.invoke_callback(m, NDiscEvent::Neighbor(na));
        Ok(())
    }

    fn handle_redirect(self: &Rc<Self>, m: &mut M, packet: Rc<Icmp6Packet>) -> Result {
        let rd = NDiscRedirect::parse(self, packet)?;
        log_ndisc!(
            self,
            "Received Redirect message from {}: Target={}, Destination={}",
            rd.get_sender_address()?,
            rd.get_target_address(),
            rd.get_destination_address()
        );
        self.invoke_callback(m, NDiscEvent::Redirect(rd));
        Ok(())
    }

    fn recv(self: &Rc<Self>, m: &mut M) -> Result {
        let packet = event_source_get_io_fd(m.event_loop(), &self.recv_event_source)
            .and_then(Icmp6Packet::receive);
        let packet = match packet {
            Ok(packet) => packet,
            Err(r) => {
                log_ndisc_errno!(self, r, "Failed to receive ICMPv6 packet, ignoring");
                return Ok(());
            }
        };
        if packet.ifindex != self.ifindex.get() {
            log_ndisc!(
                self,
                "Received an ICMPv6 packet on interface {}, expected {}, ignoring.",
                packet.ifindex,
                self.ifindex.get()
            );
            return Ok(());
        }
        // RFC 4861 section 6.1.2 wants hosts to discard these, and routers to accept them.
        let Ok(sender) = packet.get_sender_address() else {
            log_ndisc!(
                self,
                "Received an ICMPv6 packet from null address, ignoring."
            );
            return Ok(());
        };
        if sender == self.link_local_addr.get() {
            log_ndisc!(
                self,
                "Received an ICMPv6 packet sent by the same interface, ignoring."
            );
            return Ok(());
        }

        // Errors have been logged.
        let _ = match packet.get_type() {
            Err(r) => {
                log_ndisc_errno!(self, r, "Received an invalid ICMPv6 packet, ignoring");
                return Ok(());
            }
            Ok(ND_ROUTER_ADVERT) => self.handle_router(m, packet),
            Ok(ND_NEIGHBOR_ADVERT) => self.handle_neighbor(m, packet),
            Ok(ND_REDIRECT) => self.handle_redirect(m, packet),
            Ok(t) => {
                log_ndisc!(
                    self,
                    "Received an ICMPv6 packet with unexpected type {}, ignoring.",
                    t
                );
                return Ok(());
            }
        };
        Ok(())
    }

    fn send_router_solicitation(&self, m: &mut M) -> Result {
        let mut options = NDiscOptions::default();
        options
            .set_link_layer_address(SD_NDISC_OPTION_SOURCE_LL_ADDRESS, Some(self.mac_addr.get()))?;
        let fd = event_source_get_io_fd(m.event_loop(), &self.recv_event_source)?;
        let header = [ND_ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0];
        ndisc_send(
            fd,
            IN6_ADDR_ALL_ROUTERS_MULTICAST,
            &header,
            &options,
            USEC_INFINITY,
        )
    }

    fn timeout(self: &Rc<Self>, m: &mut M) -> Result {
        let t = self.retransmit_time.get();
        self.retransmit_time.set(if t == 0 {
            ndisc_timeout_compute_random(NDISC_ROUTER_SOLICITATION_INTERVAL)
        } else if t > NDISC_MAX_ROUTER_SOLICITATION_INTERVAL / 2 {
            ndisc_timeout_compute_random(NDISC_MAX_ROUTER_SOLICITATION_INTERVAL)
        } else {
            t + ndisc_timeout_compute_random(t)
        });

        let e = m.event_loop();
        let time_now = e.now(libc::CLOCK_BOOTTIME);
        let r = event_reset_time(
            e,
            &self.timeout_event_source,
            libc::CLOCK_BOOTTIME,
            time_now + self.retransmit_time.get(),
            10 * USEC_PER_MSEC,
            weak_handler(self, Self::timeout),
            self.event_priority.get().unwrap_or_default(),
            "ndisc-timeout-no-ra",
        );
        if r.is_err() {
            self.stop(m);
            return Ok(());
        }

        let next = format_timespan(self.retransmit_time.get(), USEC_PER_SEC);
        match self.send_router_solicitation(m) {
            Ok(()) => log_ndisc!(
                self,
                "Sent Router Solicitation, next solicitation in {}",
                next
            ),
            Err(r) => {
                log_ndisc_errno!(
                    self,
                    r,
                    "Failed to send Router Solicitation, next solicitation in {}, ignoring",
                    next
                );
            }
        }
        Ok(())
    }

    fn on_timeout_no_ra(self: &Rc<Self>, m: &mut M) -> Result {
        log_ndisc!(self, "No RA received before link confirmation timeout");
        // This also ends the solicitations.
        event_source_disable(m.event_loop(), &self.timeout_event_source);
        event_source_disable(m.event_loop(), &self.timeout_no_ra);
        self.invoke_callback(m, NDiscEvent::Timeout);
        Ok(())
    }

    /// Returns whether it was running.
    /// `sd_ndisc_unref()` of the last reference.
    pub fn free(&self, m: &mut M) {
        self.reset(m);
    }

    pub fn stop(&self, m: &mut M) -> bool {
        if !self.is_running() {
            return false;
        }
        log_ndisc!(self, "Stopping IPv6 Router Solicitation client");
        self.reset(m);
        true
    }

    fn setup_recv_event(self: &Rc<Self>, m: &mut M, priority: i64) -> Result {
        let fd = icmp6_bind(self.ifindex.get(), /* is_router= */ false)?;
        // Many may arrive at once, and the kernel drops what does not fit.
        if let Err(e) = fd_increase_rxbuf(fd.as_fd(), RCVBUF_SIZE) {
            log_ndisc_errno!(self, e, "Failed to increase receive buffer size, ignoring");
        }
        event_add_io(
            m.event_loop(),
            &self.recv_event_source,
            fd,
            weak_handler(self, Self::recv),
            priority,
            "ndisc-receive-router-message",
        )
    }

    fn setup_timer(self: &Rc<Self>, m: &mut M, priority: i64) -> Result {
        // See RFC 8415, section 18.2.1.
        event_reset_time_relative(
            m.event_loop(),
            &self.timeout_event_source,
            libc::CLOCK_BOOTTIME,
            USEC_PER_SEC / 2,
            USEC_PER_SEC,
            weak_handler(self, Self::timeout),
            priority,
            "ndisc-timeout",
        )?;
        event_reset_time_relative(
            m.event_loop(),
            &self.timeout_no_ra,
            libc::CLOCK_BOOTTIME,
            NDISC_TIMEOUT_NO_RA_USEC,
            10 * USEC_PER_MSEC,
            weak_handler(self, Self::on_timeout_no_ra),
            priority,
            "ndisc-timeout-no-ra",
        )
        .map(drop)
    }

    /// Returns whether it was not running yet.
    pub fn start(self: &Rc<Self>, m: &mut M) -> Result<bool> {
        let priority = self.event_priority.get().ok_or(Errno::EINVAL)?;
        if self.ifindex.get() <= 0 {
            return Err(Errno::EINVAL);
        }
        if self.is_running() {
            return Ok(false);
        }
        if let Err(r) = self
            .setup_recv_event(m, priority)
            .and_then(|()| self.setup_timer(m, priority))
        {
            self.reset(m);
            return Err(r);
        }
        log_ndisc!(self, "Started IPv6 Router Solicitation client");
        Ok(true)
    }
}
