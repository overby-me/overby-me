//! Picks an address from 169.254.0.0/16 that nobody else uses, RFC 3927.

use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::rc::Rc;

use sd_basic::ether_addr_util::{ETHER_ADDR_NULL, EtherAddr, ether_addr_is_null};
use sd_basic::id128::Id128;
use sd_basic::in_addr_util::in4_addr_is_link_local_dynamic;
use sd_basic::siphash24::siphash24;
use sd_basic::time::Usec;
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::log_interface_prefix_full;
use crate::sd_ipv4acd::{Ipv4Acd, Ipv4AcdEvent};

macro_rules! log_ipv4ll {
    ($ll:expr, $($arg:tt)*) => { log_interface_prefix_full!("IPv4LL: ", $ll, $($arg)*) };
}

const PICK_HASH_KEY: Id128 = Id128::make("15ac82a6d63f497898775d0c6902940b");
const MAC_HASH_KEY: Id128 = Id128::make("df0422983fad1452f9872ed19c70e2f2");

/// The same as for the detection of conflicts, but only with a conflict about an address that was bound.
pub type Ipv4LLEvent = Ipv4AcdEvent;

pub type Ipv4LLCallback<M> = Rc<dyn Fn(&mut M, &Rc<Ipv4LL<M>>, Ipv4LLEvent)>;
/// Tells whether the hardware address is that of one of our own interfaces.
pub type Ipv4LLCheckMacCallback<M> = Rc<dyn Fn(&mut M, &Rc<Ipv4LL<M>>, &EtherAddr) -> bool>;

pub struct Ipv4LL<M> {
    acd: Rc<Ipv4Acd<M>>,
    /// The one that `acd` is about, 0.0.0.0 for none.
    address: Cell<Ipv4Addr>,
    mac: Cell<EtherAddr>,
    /// Without one it is made from the hardware address.
    seed: Cell<Option<u64>>,
    generation: Cell<u64>,
    claimed_address: Cell<Option<Ipv4Addr>>,
    callback: RefCell<Option<Ipv4LLCallback<M>>>,
    check_mac_callback: RefCell<Option<Ipv4LLCheckMacCallback<M>>>,
}

impl<M: HasEventLoop + 'static> Ipv4LL<M> {
    pub fn new() -> Rc<Self> {
        let ll = Rc::new(Self {
            acd: Ipv4Acd::new(),
            address: Cell::new(Ipv4Addr::UNSPECIFIED),
            mac: Cell::new(ETHER_ADDR_NULL),
            seed: Cell::new(None),
            generation: Cell::new(0),
            claimed_address: Cell::new(None),
            callback: RefCell::new(None),
            check_mac_callback: RefCell::new(None),
        });
        let weak = Rc::downgrade(&ll);
        ll.acd.set_callback(Some(Rc::new(move |m, _, event| {
            if let Some(ll) = weak.upgrade() {
                ll.on_acd(m, event);
            }
        })));
        let weak = Rc::downgrade(&ll);
        ll.acd
            .set_check_mac_callback(Some(Rc::new(move |m, _, mac| {
                weak.upgrade().is_some_and(|ll| {
                    let callback = ll.check_mac_callback.borrow().clone();
                    callback.is_some_and(|callback| callback(m, &ll, mac))
                })
            })));
        ll
    }

    /// Calls the callback if it was running.
    pub fn stop(&self, m: &mut M) {
        self.acd.stop(m);
    }

    /// What the last `sd_ipv4ll_unref()` does: stops without calling the callback.
    pub fn free(&self, m: &mut M) {
        self.acd.free(m);
    }

    pub fn set_ifindex(&self, ifindex: i32) -> Result {
        self.acd.set_ifindex(ifindex)
    }

    pub fn get_ifindex(&self) -> i32 {
        self.acd.get_ifindex()
    }

    pub fn set_ifname(&self, ifname: &str) -> Result {
        self.acd.set_ifname(ifname)
    }

    /// `sd_ipv4ll_get_ifname()`
    pub fn ifname(&self) -> Result<String> {
        self.acd.ifname()
    }

    /// See [`Ipv4Acd::set_mac`].
    pub fn set_mac(&self, m: &mut M, addr: EtherAddr) -> Result {
        self.acd.set_mac(m, addr)?;
        self.mac.set(addr);
        Ok(())
    }

    /// See [`Ipv4Acd::set_timeout`].
    pub fn set_timeout(&self, usec: Usec) {
        self.acd.set_timeout(usec);
    }

    pub fn attach_event(&self, priority: i64) -> Result {
        self.acd.attach_event(priority)
    }

    pub fn detach_event(&self) {
        self.acd.detach_event();
    }

    pub fn set_callback(&self, callback: Option<Ipv4LLCallback<M>>) {
        *self.callback.borrow_mut() = callback;
    }

    pub fn set_check_mac_callback(&self, callback: Option<Ipv4LLCheckMacCallback<M>>) {
        *self.check_mac_callback.borrow_mut() = callback;
    }

    /// `ENOENT` while there is none that is ours.
    pub fn get_address(&self) -> Result<Ipv4Addr> {
        self.claimed_address.get().ok_or(Errno::ENOENT)
    }

    /// Decides which addresses are tried.
    pub fn set_address_seed(&self, seed: u64) -> Result {
        if self.is_running() {
            return Err(Errno::EBUSY);
        }
        self.seed.set(Some(seed));
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.acd.is_running()
    }

    /// The address to try first.
    pub fn set_address(&self, m: &mut M, address: Ipv4Addr) -> Result {
        if !in4_addr_is_link_local_dynamic(address) {
            return Err(Errno::EINVAL);
        }
        self.acd.set_address(m, address)?;
        self.address.set(address);
        Ok(())
    }

    fn pick_address(&self, m: &mut M) -> Result {
        let seed = self
            .seed
            .get()
            .unwrap_or_else(|| siphash24(self.mac.get(), &MAC_HASH_KEY.bytes));
        let addr = loop {
            let input = [seed.to_le_bytes(), self.generation.get().to_le_bytes()].concat();
            let h = siphash24(input, &PICK_HASH_KEY.bytes);
            self.generation.set(self.generation.get().wrapping_add(1));
            let [.., a, b] = h.to_be_bytes();
            let addr = Ipv4Addr::new(169, 254, a, b);
            if addr != self.address.get() && in4_addr_is_link_local_dynamic(addr) {
                break addr;
            }
        };
        log_ipv4ll!(self, "Picked new IP address {}.", addr);
        self.set_address(m, addr)
    }

    fn start_internal(&self, m: &mut M, reset_generation: bool) -> Result {
        if ether_addr_is_null(&self.mac.get()) {
            return Err(Errno::EINVAL);
        }
        if reset_generation {
            self.generation.set(0);
        }
        let picked_address = self.address.get().is_unspecified();
        if picked_address {
            self.pick_address(m)?;
        }
        self.acd.start(m, reset_generation).inspect_err(|_| {
            // The user may change something and try again, and that should have an effect on which address is picked.
            if picked_address {
                self.address.set(Ipv4Addr::UNSPECIFIED);
            }
        })
    }

    /// Returns whether it was not running yet.
    pub fn start(&self, m: &mut M) -> Result<bool> {
        if self.is_running() {
            return Ok(false);
        }
        self.start_internal(m, true).map(|()| true)
    }

    /// Tries the next address, after a conflict.
    pub fn restart(&self, m: &mut M) -> Result {
        self.address.set(Ipv4Addr::UNSPECIFIED);
        self.start_internal(m, false)
    }

    fn client_notify(self: &Rc<Self>, m: &mut M, event: Ipv4LLEvent) {
        let callback = self.callback.borrow().clone();
        if let Some(callback) = callback {
            callback(m, self, event);
        }
    }

    fn on_acd(self: &Rc<Self>, m: &mut M, event: Ipv4AcdEvent) {
        match event {
            Ipv4AcdEvent::Bind => {
                self.claimed_address.set(Some(self.address.get()));
                self.client_notify(m, event);
            }
            // If no address was bound yet, nobody has to know.
            Ipv4AcdEvent::Conflict if self.claimed_address.get().is_none() => {
                if self.restart(m).is_err() {
                    self.client_notify(m, Ipv4LLEvent::Stop);
                }
            }
            Ipv4AcdEvent::Stop | Ipv4AcdEvent::Conflict => {
                self.client_notify(m, event);
                self.claimed_address.set(None);
            }
        }
    }
}
