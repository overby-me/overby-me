//! Detection of address conflicts, RFC 5227.

use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use nix::sys::socket::{MsgFlags, recv};
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr, ether_addr_is_null};
use sd_basic::random_util::random_u64;
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan};
use sd_basic::{Errno, Result};
use sd_event::{HasEventLoop, SourceId};

use crate::arp_util::{
    ETHER_ARP_SIZE, arp_network_bind_raw_socket, arp_send_announcement, arp_send_probe,
    arp_update_filter,
};
use crate::event_util::{
    event_add_io, event_reset_time, event_source_disable_unref, event_source_get_io_fd,
    weak_handler,
};
use crate::network_common::Ifname;
use crate::{log_interface_prefix_full, log_interface_prefix_full_errno};

// Intervals from the RFC in seconds, in units of time that can be made shorter.
const PROBE_WAIT: Usec = 1;
const PROBE_MIN: Usec = 1;
const PROBE_MAX: Usec = 2;
const ANNOUNCE_WAIT: Usec = 2;
const TOTAL_TIME_UNITS: Usec = 7;

// Intervals from the RFC that are fixed.
const ANNOUNCE_INTERVAL_USEC: Usec = 2 * USEC_PER_SEC;
const RATE_LIMIT_INTERVAL_USEC: Usec = 60 * USEC_PER_SEC;
const DEFEND_INTERVAL_USEC: Usec = 10 * USEC_PER_SEC;

const PROBE_NUM: u32 = 3;
const ANNOUNCE_NUM: u32 = 2;
const MAX_CONFLICTS: u32 = 10;

const DEFAULT_ACD_TIMEOUT_USEC: Usec = 200 * USEC_PER_MSEC;

macro_rules! log_ipv4acd_errno {
    ($acd:expr, $($arg:tt)*) => { log_interface_prefix_full_errno!("IPv4ACD: ", $acd, $($arg)*) };
}

macro_rules! log_ipv4acd {
    ($acd:expr, $($arg:tt)*) => { log_interface_prefix_full!("IPv4ACD: ", $acd, $($arg)*) };
}

sd_basic::string_table! {
    enum Ipv4AcdState {
        Init = "init",
        Started = "started",
        WaitingProbe = "waiting-probe",
        Probing = "probing",
        WaitingAnnounce = "waiting-announce",
        Announcing = "announcing",
        Running = "running",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ipv4AcdEvent {
    Stop,
    /// The address can be used.
    Bind,
    /// Somebody else has the address. This stopped, without the event for that.
    Conflict,
}

pub type Ipv4AcdCallback<M> = Rc<dyn Fn(&mut M, &Rc<Ipv4Acd<M>>, Ipv4AcdEvent)>;
/// Tells whether the hardware address is that of one of our own interfaces.
pub type Ipv4AcdCheckMacCallback<M> = Rc<dyn Fn(&mut M, &Rc<Ipv4Acd<M>>, &EtherAddr) -> bool>;

pub struct Ipv4Acd<M> {
    state: Cell<Ipv4AcdState>,
    ifindex: Cell<i32>,
    ifname: Ifname,
    n_iteration: Cell<u32>,
    n_conflict: Cell<u32>,
    /// A second in the RFC, here a seventh of the timeout.
    time_unit_usec: Cell<Usec>,
    receive_message_event_source: Cell<Option<SourceId>>,
    timer_event_source: Cell<Option<SourceId>>,
    /// Until when a further conflict makes us give up the address.
    defend_window: Cell<Usec>,
    address: Cell<Ipv4Addr>,
    mac_addr: Cell<EtherAddr>,
    /// Set while an event loop is attached.
    event_priority: Cell<Option<i64>>,
    callback: RefCell<Option<Ipv4AcdCallback<M>>>,
    check_mac_callback: RefCell<Option<Ipv4AcdCheckMacCallback<M>>>,
}

/// The fields of `struct ether_arp` that matter.
struct Arp {
    op: u16,
    sha: EtherAddr,
    spa: Ipv4Addr,
    tpa: Ipv4Addr,
}

impl Arp {
    #[rustfmt::skip]
    fn new(packet: &[u8; ETHER_ARP_SIZE]) -> Self {
        let &[
            _, _, _, _, _, _, op0, op1,
            h0, h1, h2, h3, h4, h5, s0, s1, s2, s3,
            _, _, _, _, _, _, t0, t1, t2, t3,
        ] = packet;
        Self {
            op: u16::from_be_bytes([op0, op1]),
            sha: [h0, h1, h2, h3, h4, h5],
            spa: Ipv4Addr::new(s0, s1, s2, s3),
            tpa: Ipv4Addr::new(t0, t1, t2, t3),
        }
    }
}

impl<M: HasEventLoop + 'static> Ipv4Acd<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            state: Cell::new(Ipv4AcdState::Init),
            ifindex: Cell::new(0),
            ifname: Ifname::default(),
            n_iteration: Cell::new(0),
            n_conflict: Cell::new(0),
            time_unit_usec: Cell::new(DEFAULT_ACD_TIMEOUT_USEC / TOTAL_TIME_UNITS),
            receive_message_event_source: Cell::new(None),
            timer_event_source: Cell::new(None),
            defend_window: Cell::new(0),
            address: Cell::new(Ipv4Addr::UNSPECIFIED),
            mac_addr: Cell::new(ETHER_ADDR_NULL),
            event_priority: Cell::new(None),
            callback: RefCell::new(None),
            check_mac_callback: RefCell::new(None),
        })
    }

    fn set_state(&self, st: Ipv4AcdState, reset_counter: bool) {
        let old = self.state.get();
        if st != old {
            log_ipv4acd!(self, "{} -> {}", old, st);
        }
        if st == old && !reset_counter {
            self.n_iteration
                .set(self.n_iteration.get().saturating_add(1));
        } else {
            self.state.set(st);
            self.n_iteration.set(0);
        }
    }

    /// `ipv4acd_reset()`. What the last `sd_ipv4acd_unref()` does: stops without calling the callback.
    pub fn free(&self, m: &mut M) {
        event_source_disable_unref(m.event_loop(), &self.timer_event_source);
        event_source_disable_unref(m.event_loop(), &self.receive_message_event_source);
        self.set_state(Ipv4AcdState::Init, true);
    }

    fn client_notify(self: &Rc<Self>, m: &mut M, event: Ipv4AcdEvent) {
        let callback = self.callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self, event);
        }
    }

    /// Calls the callback if it was running.
    pub fn stop(self: &Rc<Self>, m: &mut M) {
        let was_running = self.is_running();
        self.free(m);
        if was_running {
            log_ipv4acd!(self, "STOPPED");
            self.client_notify(m, Ipv4AcdEvent::Stop);
        }
    }

    fn set_next_wakeup(self: &Rc<Self>, m: &mut M, usec: Usec, random_usec: Usec) -> Result {
        let random = if random_usec > 0 {
            random_u64() % random_usec
        } else {
            0
        };
        let e = m.event_loop();
        let time_now = e.now(libc::CLOCK_BOOTTIME);
        event_reset_time(
            e,
            &self.timer_event_source,
            libc::CLOCK_BOOTTIME,
            time_now + usec + random,
            0,
            weak_handler(self, Self::on_timeout),
            self.event_priority.get().unwrap_or_default(),
            "ipv4acd-timer",
        )
        .map(drop)
    }

    fn on_timeout(self: &Rc<Self>, m: &mut M) -> Result {
        // Errors have been logged.
        if self.advance(m).is_err() {
            self.stop(m);
        }
        Ok(())
    }

    /// Does what the state is about and goes to the next one.
    fn advance(self: &Rc<Self>, m: &mut M) -> Result {
        let (ifindex, address, mac_addr) =
            (self.ifindex.get(), self.address.get(), self.mac_addr.get());
        let time_unit_usec = self.time_unit_usec.get();
        match self.state.get() {
            Ipv4AcdState::Started => {
                self.defend_window.set(0);
                log_ipv4acd!(
                    self,
                    "Started on address {} with a max timeout of {}",
                    address,
                    format_timespan(TOTAL_TIME_UNITS * time_unit_usec, USEC_PER_MSEC)
                );
                self.set_state(Ipv4AcdState::WaitingProbe, true);
                let mut delay = 0;
                if self.n_conflict.get() >= MAX_CONFLICTS {
                    delay = RATE_LIMIT_INTERVAL_USEC;
                    log_ipv4acd!(
                        self,
                        "Max conflicts reached, delaying by {}",
                        format_timespan(delay, 0)
                    );
                }
                self.set_next_wakeup(m, delay, PROBE_WAIT * time_unit_usec)
            }

            Ipv4AcdState::WaitingProbe | Ipv4AcdState::Probing => {
                event_source_get_io_fd(m.event_loop(), &self.receive_message_event_source)
                    .and_then(|fd| arp_send_probe(fd, ifindex, address, &mac_addr))
                    .map_err(|r| log_ipv4acd_errno!(self, r, "Failed to send ARP probe"))?;
                log_ipv4acd!(self, "Probing {}", address);

                if self.n_iteration.get() < PROBE_NUM - 2 {
                    self.set_state(Ipv4AcdState::Probing, false);
                    self.set_next_wakeup(
                        m,
                        PROBE_MIN * time_unit_usec,
                        (PROBE_MAX - PROBE_MIN) * time_unit_usec,
                    )
                } else {
                    self.set_state(Ipv4AcdState::WaitingAnnounce, true);
                    self.set_next_wakeup(m, ANNOUNCE_WAIT * time_unit_usec, 0)
                }
            }

            Ipv4AcdState::Announcing if self.n_iteration.get() >= ANNOUNCE_NUM - 1 => {
                self.set_state(Ipv4AcdState::Running, false);
                Ok(())
            }

            Ipv4AcdState::Announcing | Ipv4AcdState::WaitingAnnounce => {
                self.send_announcement(m)?;
                log_ipv4acd!(self, "Announcing {}", address);

                self.set_state(Ipv4AcdState::Announcing, false);
                self.set_next_wakeup(m, ANNOUNCE_INTERVAL_USEC, 0)?;
                if self.n_iteration.get() == 0 {
                    self.n_conflict.set(0);
                    self.client_notify(m, Ipv4AcdEvent::Bind);
                }
                Ok(())
            }

            // The timer is off.
            Ipv4AcdState::Init | Ipv4AcdState::Running => Ok(()),
        }
    }

    fn send_announcement(&self, m: &mut M) -> Result {
        event_source_get_io_fd(m.event_loop(), &self.receive_message_event_source)
            .and_then(|fd| {
                arp_send_announcement(
                    fd,
                    self.ifindex.get(),
                    self.address.get(),
                    &self.mac_addr.get(),
                )
            })
            .map_err(|r| log_ipv4acd_errno!(self, r, "Failed to send ARP announcement"))
    }

    fn arp_conflict(self: &Rc<Self>, m: &mut M, arp: &Arp, announced: bool) -> bool {
        // RFC 5227 section 2.1.1: the address is in use by another host if "the host receives any ARP packet (Request *or* Reply)
        // [...] where the packet's 'sender IP address' is the address being probed for".
        if arp.spa == self.address.get() {
            return true;
        }
        if announced {
            return false;
        }
        // The same goes for "any ARP Probe where the packet's 'target IP address' is the address being probed for, and the packet's
        // 'sender hardware address' is not the hardware address of any of the host's interfaces".
        if arp.op != libc::ARPOP_REQUEST
            || !arp.spa.is_unspecified()
            || arp.tpa != self.address.get()
        {
            return false;
        }
        let check_mac_callback = self.check_mac_callback.borrow().clone();
        !check_mac_callback.is_some_and(|callback| callback(m, self, &arp.sha))
    }

    fn on_conflict(self: &Rc<Self>, m: &mut M) {
        self.n_conflict.set(self.n_conflict.get().saturating_add(1));
        log_ipv4acd!(
            self,
            "Conflict on {} ({})",
            self.address.get(),
            self.n_conflict.get()
        );
        self.free(m);
        self.client_notify(m, Ipv4AcdEvent::Conflict);
    }

    fn on_packet(self: &Rc<Self>, m: &mut M) -> Result {
        let mut packet = [0; ETHER_ARP_SIZE];
        let fd = event_source_get_io_fd(m.event_loop(), &self.receive_message_event_source)?;
        match recv(fd.as_raw_fd(), &mut packet, MsgFlags::empty()) {
            Ok(ETHER_ARP_SIZE) => {}
            Ok(_) => {
                log_ipv4acd!(self, "Ignoring too short ARP packet.");
                return Ok(());
            }
            Err(r) if errno_is_transient(r) || errno_is_disconnect(r) => return Ok(()),
            Err(r) => {
                log_ipv4acd_errno!(self, r, "Failed to read ARP packet");
                self.stop(m);
                return Ok(());
            }
        }
        let arp = Arp::new(&packet);

        if !self.is_bound() {
            if self.arp_conflict(m, &arp, false) {
                self.on_conflict(m);
            }
        } else if self.arp_conflict(m, &arp, true) {
            let ts = m.event_loop().now(libc::CLOCK_BOOTTIME);
            if ts <= self.defend_window.get() {
                self.on_conflict(m);
                return Ok(());
            }
            self.defend_window.set(ts + DEFEND_INTERVAL_USEC);
            if self.send_announcement(m).is_err() {
                self.stop(m);
                return Ok(());
            }
            log_ipv4acd!(self, "Defending {}", self.address.get());
        }
        Ok(())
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

    /// 0 if none was set.
    pub fn get_ifindex(&self) -> i32 {
        self.ifindex.get()
    }

    pub fn set_ifname(&self, ifname: &str) -> Result {
        if !ifname_valid_full(ifname, IfnameValidFlags::ALTERNATIVE) {
            return Err(Errno::EINVAL);
        }
        self.ifname.set(Some(ifname.into()));
        Ok(())
    }

    /// `sd_ipv4acd_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    /// How long the detection takes in total, at least 1 ms and at most a minute. 0 is the default.
    pub fn set_timeout(&self, usec: Usec) {
        let usec = if usec == 0 {
            DEFAULT_ACD_TIMEOUT_USEC
        } else {
            usec
        };
        self.time_unit_usec.set(
            usec.clamp(USEC_PER_MSEC, USEC_PER_MINUTE)
                .div_ceil(TOTAL_TIME_UNITS),
        );
    }

    fn update_filter(&self, m: &mut M) -> Result {
        let fd = event_source_get_io_fd(m.event_loop(), &self.receive_message_event_source)?;
        arp_update_filter(fd, self.address.get(), &self.mac_addr.get())
    }

    /// If this fails while it was running, it is not any longer, without the event for that.
    pub fn set_mac(&self, m: &mut M, addr: EtherAddr) -> Result {
        if ether_addr_is_null(&addr) {
            return Err(Errno::EINVAL);
        }
        self.mac_addr.set(addr);
        if !self.is_running() {
            return Ok(());
        }
        self.update_filter(m).inspect_err(|_| self.free(m))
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

    pub fn set_callback(&self, callback: Option<Ipv4AcdCallback<M>>) {
        *self.callback.borrow_mut() = callback;
    }

    pub fn set_check_mac_callback(&self, callback: Option<Ipv4AcdCheckMacCallback<M>>) {
        *self.check_mac_callback.borrow_mut() = callback;
    }

    /// While it is running it starts over with another address. If that fails, see [`Self::set_mac`].
    pub fn set_address(self: &Rc<Self>, m: &mut M, address: Ipv4Addr) -> Result {
        if address.is_unspecified() {
            return Err(Errno::EINVAL);
        }
        if self.address.replace(address) == address || !self.is_running() {
            return Ok(());
        }
        self.update_filter(m)
            .and_then(|()| self.set_next_wakeup(m, 0, 0))
            .inspect_err(|_| self.free(m))?;
        self.set_state(Ipv4AcdState::Started, true);
        Ok(())
    }

    /// 0.0.0.0 if none was set.
    pub fn get_address(&self) -> Ipv4Addr {
        self.address.get()
    }

    pub fn is_running(&self) -> bool {
        self.state.get() != Ipv4AcdState::Init
    }

    /// Whether the address can be used.
    pub fn is_bound(&self) -> bool {
        matches!(
            self.state.get(),
            Ipv4AcdState::Announcing | Ipv4AcdState::Running
        )
    }

    /// `EBUSY` if it is running. After too many conflicts, unless they are reset, it waits for a minute first.
    pub fn start(self: &Rc<Self>, m: &mut M, reset_conflicts: bool) -> Result {
        let priority = self.event_priority.get().ok_or(Errno::EINVAL)?;
        let (ifindex, address, mac_addr) =
            (self.ifindex.get(), self.address.get(), self.mac_addr.get());
        if ifindex <= 0 || address.is_unspecified() || ether_addr_is_null(&mac_addr) {
            return Err(Errno::EINVAL);
        }
        if self.is_running() {
            return Err(Errno::EBUSY);
        }

        let fd = arp_network_bind_raw_socket(ifindex, address, &mac_addr)?;
        if reset_conflicts {
            self.n_conflict.set(0);
        }
        event_add_io(
            m.event_loop(),
            &self.receive_message_event_source,
            fd,
            weak_handler(self, Self::on_packet),
            priority,
            "ipv4acd-receive-message",
        )
        .and_then(|()| self.set_next_wakeup(m, 0, 0))
        .inspect_err(|_| self.free(m))?;
        self.set_state(Ipv4AcdState::Started, true);
        Ok(())
    }
}
