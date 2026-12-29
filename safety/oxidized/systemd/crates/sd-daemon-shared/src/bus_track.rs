//! `src/libsystemd/sd-bus/bus-track.c`: clients that are interested in something.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use indexmap::IndexMap;
use sd_basic::{Errno, Result, log_debug_errno_field};
use sd_bus::bus_internal::service_name_is_valid;
use sd_bus::{Bus, Message};

use crate::bus_event::{BusSlot, HasBus, bus_add_match_async, connection};

/// Called when the last name is gone.
pub type BusTrackHandler<M> = Rc<dyn Fn(&mut M, &BusTrack<M>)>;

struct TrackItem<M> {
    n_ref: u32,
    /// Tells that the name lost its owner.
    _slot: BusSlot<M>,
}

pub(crate) struct TrackData<M> {
    bus: Bus,
    handler: Option<BusTrackHandler<M>>,
    names: RefCell<IndexMap<String, TrackItem<M>>>,
    /// Whether to count how often a name was added.
    recursive: Cell<bool>,
}

/// `sd_bus_track`: when a client leaves the bus it is removed, and when the last one is removed the handler is called.
/// Clones are the same track, which ends with the last one.
pub struct BusTrack<M>(Rc<TrackData<M>>);

impl<M> Clone for BusTrack<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<M> BusTrack<M> {
    /// How many names there are, no matter how often each was added.
    pub fn count(&self) -> usize {
        self.0.names.borrow().len()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.names.borrow().contains_key(name)
    }

    /// How often `name` was added.
    pub fn count_name(&self, name: &str) -> u32 {
        self.0.names.borrow().get(name).map_or(0, |i| i.n_ref)
    }

    pub fn names(&self) -> Vec<String> {
        self.0.names.borrow().keys().cloned().collect()
    }

    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// EINVAL if the message came in on another connection than the one the track is for.
    fn sender(&self, message: &Message) -> Result<String> {
        if message.bus().as_ref() != Some(&self.0.bus) {
            return Err(Errno::EINVAL);
        }
        message.sender().map(Into::into).ok_or(Errno::EINVAL)
    }

    pub fn count_sender(&self, message: &Message) -> Result<u32> {
        Ok(self.count_name(&self.sender(message)?))
    }
}

impl<M: HasBus> BusTrack<M> {
    /// `sd_bus_track_new()`
    pub fn new(m: &mut M, bus: &Bus, handler: Option<BusTrackHandler<M>>) -> Result<Self> {
        if !bus.is_bus_client() {
            return Err(Errno::EINVAL);
        }
        let data = TrackData {
            bus: bus.clone(),
            handler,
            names: RefCell::default(),
            recursive: Cell::new(false),
        };
        let track = Self(Rc::new(data));
        let c = connection(m, bus).ok_or(Errno::ENOTCONN)?;
        c.tracks.retain(|t| t.strong_count() > 0);
        c.tracks.push(Rc::downgrade(&track.0));
        track.add_to_queue(m);
        Ok(track)
    }

    /// EBUSY if there are names already.
    pub fn set_recursive(&self, b: bool) -> Result {
        if self.count() > 0 && self.0.recursive.get() != b {
            return Err(Errno::EBUSY);
        }
        self.0.recursive.set(b);
        Ok(())
    }

    /// Has the handler called because there is no name, unless there is one.
    fn add_to_queue(&self, m: &mut M) {
        if self.0.handler.is_none() || self.count() > 0 {
            return;
        }
        if let Some(c) = connection(m, &self.0.bus)
            && !c
                .track_queue
                .iter()
                .any(|t| std::ptr::eq(t.as_ptr(), Rc::as_ptr(&self.0)))
        {
            c.track_queue.push(Rc::downgrade(&self.0));
        }
    }

    fn remove_from_queue(&self, m: &mut M) {
        if let Some(c) = connection(m, &self.0.bus) {
            c.track_queue
                .retain(|t| !std::ptr::eq(t.as_ptr(), Rc::as_ptr(&self.0)));
        }
    }

    fn remove_name_fully(&self, m: &mut M, name: &str) -> bool {
        let item = self.0.names.borrow_mut().shift_remove(name);
        if item.is_none() {
            return false;
        }
        self.add_to_queue(m);
        true
    }

    /// `sd_bus_track_add_name()`: returns whether the name is new. Asks the bus whether it exists, and waits for the
    /// answer.
    pub fn add_name(&self, m: &mut M, name: &str) -> Result<bool> {
        if !service_name_is_valid(name) {
            return Err(Errno::EINVAL);
        }
        if let Some(i) = self.0.names.borrow_mut().get_mut(name) {
            if self.0.recursive.get() {
                i.n_ref = i.n_ref.checked_add(1).ok_or(Errno::EOVERFLOW)?;
            }
            return Ok(false);
        }

        // First subscribe, then look whether the name exists, so that its end cannot be missed.
        self.remove_from_queue(m);
        let rule = format!(
            "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',\
             interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"
        );
        let (weak, weak_install, install_name) = (
            Rc::downgrade(&self.0),
            Rc::downgrade(&self.0),
            name.to_owned(),
        );
        let r = bus_add_match_async(
            m,
            &self.0.bus,
            &rule,
            Rc::new(move |m, message| {
                if let Some(track) = weak.upgrade()
                    && let Ok((name, _, _)) = message.read_args::<(&str, &str, &str)>()
                {
                    BusTrack(track).remove_name_fully(m, name);
                }
                false
            }),
            Some(Rc::new(move |m, reply| {
                if let Some(e) = reply.error()
                    && let Some(track) = weak_install.upgrade()
                {
                    log_debug_errno_field!(
                        e,
                        "Failed to install match for tracking name '{install_name}': {e}"
                    );
                    BusTrack(track).remove_name_fully(m, &install_name);
                }
            })),
        );
        let r = r.and_then(|slot| {
            self.0.bus.get_name_creds(name, 0).map_err(|e| e.errno())?;
            Ok(slot)
        });
        match r {
            Ok(slot) => {
                self.0.names.borrow_mut().insert(
                    name.into(),
                    TrackItem {
                        n_ref: 1,
                        _slot: slot,
                    },
                );
                Ok(true)
            }
            Err(e) => {
                self.add_to_queue(m);
                Err(e)
            }
        }
    }

    /// `sd_bus_track_remove_name()`: returns whether the name was there.
    pub fn remove_name(&self, m: &mut M, name: &str) -> bool {
        match self.0.names.borrow_mut().get_mut(name) {
            None => return false,
            Some(i) if i.n_ref > 1 => {
                i.n_ref -= 1;
                return true;
            }
            Some(_) => (),
        }
        self.remove_name_fully(m, name)
    }

    pub fn add_sender(&self, m: &mut M, message: &Message) -> Result<bool> {
        let sender = self.sender(message)?;
        self.add_name(m, &sender)
    }

    pub fn remove_sender(&self, m: &mut M, message: &Message) -> Result<bool> {
        let sender = self.sender(message)?;
        Ok(self.remove_name(m, &sender))
    }
}

pub(crate) fn bus_track_dispatch<M: HasBus>(m: &mut M, track: &Weak<TrackData<M>>) {
    // It may have been given up, or have a name again.
    if let Some(track) = track.upgrade()
        && track.names.borrow().is_empty()
        && let Some(handler) = track.handler.clone()
    {
        handler(m, &BusTrack(track));
    }
}

/// `bus_track_close()` for all tracks: with the connection all clients are gone.
pub(crate) fn bus_track_close_all<M: HasBus>(m: &mut M, bus: &Bus) {
    let tracks = connection(m, bus).map_or_else(Vec::new, |c| std::mem::take(&mut c.tracks));
    for track in tracks {
        let had_names = track
            .upgrade()
            .is_some_and(|t| !std::mem::take(&mut *t.names.borrow_mut()).is_empty());
        if had_names {
            bus_track_dispatch(m, &track);
        }
    }
}
