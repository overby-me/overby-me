//! Keeps a list of the neighbors that announce themselves with LLDP.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::rc::Rc;

use nix::sys::socket::{MsgFlags, recv};
use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr, ether_addr_is_null};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full, next_datagram_size_fd};
use sd_basic::time::{TripleTimestamp, now, timespec_load};
use sd_basic::{Errno, Result};
use sd_event::{HasEventLoop, SourceId};
use sd_varlink::json::Value;

use crate::event_util::{
    event_add_io, event_reset_time, event_source_disable, event_source_disable_unref,
    event_source_get_io_fd, weak_handler,
};
use crate::lldp_neighbor::{LldpNeighbor, LldpNeighborId};
use crate::lldp_network::lldp_network_bind_raw_socket;
use crate::network_common::Ifname;
use crate::{log_interface_prefix_full, log_interface_prefix_full_errno};

const LLDP_DEFAULT_NEIGHBORS_MAX: u64 = 128;

const SIOCGSTAMPNS: libc::Ioctl = 0x8907;

macro_rules! log_lldp_rx_errno {
    ($lldp_rx:expr, $($arg:tt)*) => { log_interface_prefix_full_errno!("LLDP Rx: ", $lldp_rx, $($arg)*) };
}

macro_rules! log_lldp_rx {
    ($lldp_rx:expr, $($arg:tt)*) => { log_interface_prefix_full!("LLDP Rx: ", $lldp_rx, $($arg)*) };
}

sd_basic::string_table! {
    pub enum LldpRxEvent {
        Added = "added",
        Removed = "removed",
        Updated = "updated",
        /// The same again, so it is kept for longer.
        Refreshed = "refreshed",
    }
}

pub type LldpRxCallback<M> = Rc<dyn Fn(&mut M, &Rc<LldpRx<M>>, LldpRxEvent, &Rc<LldpNeighbor>)>;

pub struct LldpRx<M> {
    ifindex: Cell<i32>,
    ifname: Ifname,
    /// Set while an event loop is attached.
    event_priority: Cell<Option<i64>>,
    /// Exists while this is running.
    io_event_source: Cell<Option<SourceId>>,
    timer_event_source: Cell<Option<SourceId>>,
    neighbors: RefCell<BTreeMap<LldpNeighborId, Rc<LldpNeighbor>>>,
    neighbors_max: Cell<u64>,
    callback: RefCell<Option<LldpRxCallback<M>>>,
    capability_mask: Cell<u16>,
    filter_address: Cell<EtherAddr>,
}

/// When the last packet came in, if the socket knows.
fn last_timestamp(fd: BorrowedFd<'_>) -> Option<TripleTimestamp> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the kernel writes a timespec.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), SIOCGSTAMPNS, &raw mut ts) };
    (r >= 0).then(|| TripleTimestamp::from_realtime(timespec_load(&ts)))
}

impl<M: HasEventLoop + 'static> LldpRx<M> {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            ifindex: Cell::new(0),
            ifname: Ifname::default(),
            event_priority: Cell::new(None),
            io_event_source: Cell::new(None),
            timer_event_source: Cell::new(None),
            neighbors: RefCell::default(),
            neighbors_max: Cell::new(LLDP_DEFAULT_NEIGHBORS_MAX),
            callback: RefCell::new(None),
            capability_mask: Cell::new(u16::MAX),
            filter_address: Cell::new(ETHER_ADDR_NULL),
        })
    }

    fn invoke_callback(self: &Rc<Self>, m: &mut M, event: LldpRxEvent, n: &Rc<LldpNeighbor>) {
        let Some(callback) = self.callback.borrow().clone() else {
            log_lldp_rx!(self, "Received '{}' event.", event);
            return;
        };
        log_lldp_rx!(self, "Invoking callback for '{}' event.", event);
        callback(m, self, event, n);
    }

    /// The neighbor that expires next.
    fn peek(&self) -> Option<Rc<LldpNeighbor>> {
        self.neighbors
            .borrow()
            .values()
            .min_by_key(|n| n.until.get())
            .cloned()
    }

    fn unlink(&self, n: &LldpNeighbor) {
        self.neighbors.borrow_mut().remove(&n.id);
    }

    /// Removes the neighbors that have expired, and more until there is room for `extra` new ones.
    fn make_space(self: &Rc<Self>, m: &mut M, extra: u64) {
        let mut t = None;
        while let Some(n) = self.peek() {
            let is_full = self.neighbors.borrow().len() as u64
                > self.neighbors_max.get().saturating_sub(extra);
            if !is_full && n.until.get() > *t.get_or_insert_with(|| now(libc::CLOCK_BOOTTIME)) {
                break;
            }
            self.unlink(&n);
            self.invoke_callback(m, LldpRxEvent::Removed, &n);
        }
    }

    fn keep_neighbor(&self, n: &LldpNeighbor) -> bool {
        if n.get_ttl() == 0 {
            return false;
        }
        let filter = self.filter_address.get();
        if !ether_addr_is_null(&filter) && filter == n.get_source_address() {
            return false;
        }
        // Neighbors that do not tell their capabilities are kept.
        n.get_enabled_capabilities()
            .map_or(true, |c| c & self.capability_mask.get() != 0)
    }

    fn add_neighbor(self: &Rc<Self>, m: &mut M, n: LldpNeighbor) {
        let keep = self.keep_neighbor(&n);
        let old = self.neighbors.borrow().get(&n.id).cloned();
        if let Some(old) = &old {
            if !keep {
                self.unlink(old);
                self.invoke_callback(m, LldpRxEvent::Removed, old);
                return;
            }
            if n.is_same_frame(old) {
                old.timestamp.set(n.timestamp.get());
                let _ = self.start_timer(m, Some(old));
                self.invoke_callback(m, LldpRxEvent::Refreshed, old);
                return;
            }
            self.unlink(old);
        } else if !keep {
            return;
        }

        self.make_space(m, 1);
        let n = Rc::new(n);
        self.neighbors
            .borrow_mut()
            .insert(n.id.clone(), Rc::clone(&n));
        let _ = self.start_timer(m, Some(&n));
        self.invoke_callback(
            m,
            if old.is_some() {
                LldpRxEvent::Updated
            } else {
                LldpRxEvent::Added
            },
            &n,
        );
    }

    fn receive_datagram(self: &Rc<Self>, m: &mut M) -> Result {
        let ignore = |r: Errno| errno_is_transient(r) || errno_is_disconnect(r);
        let fd = event_source_get_io_fd(m.event_loop(), &self.io_event_source)?;
        let space = match next_datagram_size_fd(fd) {
            Ok(space) => space,
            Err(r) => {
                if !ignore(r) {
                    log_lldp_rx_errno!(
                        self,
                        r,
                        "Failed to determine datagram size to read, ignoring"
                    );
                }
                return Ok(());
            }
        };
        let mut raw = vec![0; space];
        match recv(fd.as_raw_fd(), &mut raw, MsgFlags::MSG_DONTWAIT) {
            Ok(length) if length == space => {}
            Ok(_) => {
                log_lldp_rx!(self, "Packet size mismatch, ignoring");
                return Ok(());
            }
            Err(r) => {
                if !ignore(r) {
                    log_lldp_rx_errno!(self, r, "Failed to read LLDP datagram, ignoring");
                }
                return Ok(());
            }
        }
        let timestamp = last_timestamp(fd).unwrap_or_else(TripleTimestamp::now);

        if let Ok(n) = LldpNeighbor::parse(raw, timestamp) {
            self.add_neighbor(m, n);
            log_lldp_rx!(self, "Successfully processed LLDP datagram.");
        }
        Ok(())
    }

    fn reset(&self, m: &mut M) {
        event_source_disable_unref(m.event_loop(), &self.timer_event_source);
        event_source_disable_unref(m.event_loop(), &self.io_event_source);
    }

    pub fn is_running(&self) -> bool {
        self.io_event_source.get().is_some()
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
        let fd = lldp_network_bind_raw_socket(self.ifindex.get())?;
        event_add_io(
            m.event_loop(),
            &self.io_event_source,
            fd,
            weak_handler(self, Self::receive_datagram),
            priority,
            "lldp-rx-io",
        )?;
        log_lldp_rx!(self, "Started LLDP client");
        Ok(true)
    }

    /// Forgets all neighbors, without a callback. Returns whether it was running.
    pub fn stop(&self, m: &mut M) -> bool {
        if !self.is_running() {
            return false;
        }
        log_lldp_rx!(self, "Stopping LLDP client");
        self.reset(m);
        self.neighbors.borrow_mut().clear();
        true
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        if self.is_running() || self.event_priority.get().is_some() {
            return Err(Errno::EBUSY);
        }
        self.event_priority.set(Some(priority));
        Ok(())
    }

    pub fn detach_event(&self, m: &mut M) -> Result {
        if self.is_running() {
            return Err(Errno::EBUSY);
        }
        self.reset(m);
        self.event_priority.set(None);
        Ok(())
    }

    pub fn set_callback(&self, callback: Option<LldpRxCallback<M>>) {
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

    /// `sd_lldp_rx_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.ifname.get(self.ifindex.get())
    }

    fn on_timer_event(self: &Rc<Self>, m: &mut M) -> Result {
        self.make_space(m, 0);
        if let Err(r) = self.start_timer(m, None) {
            log_lldp_rx_errno!(self, r, "Failed to restart timer, ignoring");
        }
        Ok(())
    }

    /// Begins the lifetime of the neighbor, if there is one, and sets the timer to when the first of all expires.
    fn start_timer(self: &Rc<Self>, m: &mut M, neighbor: Option<&LldpNeighbor>) -> Result {
        if let Some(neighbor) = neighbor {
            neighbor.start_ttl();
        }
        let Some(n) = self.peek() else {
            event_source_disable(m.event_loop(), &self.timer_event_source);
            return Ok(());
        };
        event_reset_time(
            m.event_loop(),
            &self.timer_event_source,
            libc::CLOCK_BOOTTIME,
            n.until.get(),
            0,
            weak_handler(self, Self::on_timer_event),
            self.event_priority.get().unwrap_or_default(),
            "lldp-rx-timer",
        )
        .map(drop)
    }

    /// Sorted by chassis and port.
    pub fn get_neighbors(&self) -> Vec<Rc<LldpNeighbor>> {
        self.neighbors.borrow().values().cloned().collect()
    }

    /// An array, which can be empty.
    pub fn build_neighbors_json(&self) -> Value {
        self.neighbors
            .borrow()
            .values()
            .map(|n| n.build_json())
            .collect()
    }

    pub fn set_neighbors_max(self: &Rc<Self>, m: &mut M, max: u64) -> Result {
        if max == 0 {
            return Err(Errno::EINVAL);
        }
        self.neighbors_max.set(max);
        self.make_space(m, 0);
        Ok(())
    }

    /// Only neighbors with one of the capabilities `SD_LLDP_SYSTEM_CAPABILITIES_*` enabled are kept.
    pub fn match_capabilities(&self, mask: u16) -> Result {
        if mask == 0 {
            return Err(Errno::EINVAL);
        }
        self.capability_mask.set(mask);
        Ok(())
    }

    /// Ignores this sender. Some bridges send back our own packets.
    pub fn set_filter_address(&self, addr: Option<EtherAddr>) {
        self.filter_address.set(addr.unwrap_or(ETHER_ADDR_NULL));
    }
}
