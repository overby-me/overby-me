//! The asynchronous half of `sd-netlink.c` and `netlink-slot.c`: callbacks for replies and notifications, on an event
//! loop.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::ops::Deref;
use std::os::fd::{AsFd, AsRawFd};
use std::rc::Rc;

use sd_basic::errno::errno_is_transient;
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_sub_unsigned};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_event::{Enabled, HasEventLoop, SourceId};

use crate::netlink_types_rtnl::*;
use crate::sd_netlink::timespan_to_timestamp;
use crate::{Message, Netlink};

/// A high limit, to catch programming errors.
const REPLY_CALLBACKS_MAX: usize = u16::MAX as usize;

const RTNLGRP_LINK: u32 = 1;
const RTNLGRP_NEIGH: u32 = 3;
const RTNLGRP_TC: u32 = 4;
const RTNLGRP_IPV4_IFADDR: u32 = 5;
const RTNLGRP_IPV4_ROUTE: u32 = 7;
const RTNLGRP_IPV4_RULE: u32 = 8;
const RTNLGRP_IPV6_IFADDR: u32 = 9;
const RTNLGRP_IPV6_ROUTE: u32 = 11;
const RTNLGRP_IPV6_RULE: u32 = 19;
const RTNLGRP_NEXTHOP: u32 = 32;

/// Gets the first message of the reply, which may be an error, see [`Message::errno`]. If the request was for a dump
/// that found nothing, that is a message without attributes.
pub type ReplyHandler<M> = Rc<dyn Fn(&mut M, &mut Message) -> Result>;

/// Returns false if the matches that were added earlier shall see the message, too.
pub type MatchHandler<M> = Rc<dyn Fn(&mut M, &mut Message) -> Result<bool>>;

/// Refers to a callback, and to nothing once a reply arrived or it was [disconnected](EventNetlink::disconnect).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetlinkSlot(Slot);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Reply(u32),
    Match(u64),
}

struct ReplyCallback<M> {
    handler: ReplyHandler<M>,
    timeout: Usec,
    description: &'static str,
}

struct MatchCallback<M> {
    id: u64,
    message_type: u16,
    /// Of generic netlink, 0 for all.
    cmd: u8,
    groups: Vec<u32>,
    handler: MatchHandler<M>,
    description: &'static str,
}

struct Callbacks<M> {
    replies: HashMap<u32, ReplyCallback<M>>,
    /// With the serials.
    timeouts: BTreeSet<(Usec, u32)>,
    /// The one that was added last comes first.
    matches: Vec<Rc<MatchCallback<M>>>,
    next_match: u64,
    sources: Option<(SourceId, SourceId)>,
}

struct Shared<M> {
    nl: Netlink,
    callbacks: RefCell<Callbacks<M>>,
    processing: Cell<bool>,
}

/// A connection to the kernel that is watched by the event loop of `M`. Clones share it. It also is a [`Netlink`].
pub struct EventNetlink<M>(Rc<Shared<M>>);

impl<M> Clone for EventNetlink<M> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<M> Deref for EventNetlink<M> {
    type Target = Netlink;

    fn deref(&self) -> &Netlink {
        &self.0.nl
    }
}

fn quoted(description: &str) -> String {
    if description.is_empty() {
        String::new()
    } else {
        format!("'{description}' ")
    }
}

impl<M> EventNetlink<M> {
    pub fn new(nl: Netlink) -> Self {
        Self(Rc::new(Shared {
            nl,
            callbacks: RefCell::new(Callbacks {
                replies: HashMap::new(),
                timeouts: BTreeSet::new(),
                matches: Vec::new(),
                next_match: 0,
                sources: None,
            }),
            processing: Cell::new(false),
        }))
    }

    /// `netlink_get_reply_callback_count()`
    pub fn reply_callback_count(&self) -> usize {
        self.0.callbacks.borrow().replies.len()
    }

    /// `sd_netlink_call_async()`: sends the message and calls `handler` with the reply, or an error message with
    /// `ETIMEDOUT`. A timeout of 0 stands for the default.
    pub fn call_async(
        &self,
        message: &mut Message,
        handler: ReplyHandler<M>,
        timeout: Usec,
        description: &'static str,
    ) -> Result<NetlinkSlot> {
        self.check_pid()?;
        if self.reply_callback_count() >= REPLY_CALLBACKS_MAX {
            return Err(Errno::EXFULL);
        }
        let timeout = timespan_to_timestamp(timeout);
        let serial = self.send(message)?;
        self.0.nl.0.reply_callbacks.borrow_mut().insert(serial);
        let mut c = self.0.callbacks.borrow_mut();
        c.replies.insert(
            serial,
            ReplyCallback {
                handler,
                timeout,
                description,
            },
        );
        if timeout != USEC_INFINITY {
            c.timeouts.insert((timeout, serial));
        }
        Ok(NetlinkSlot(Slot::Reply(serial)))
    }

    pub(crate) fn add_match_internal(
        &self,
        groups: &[u32],
        message_type: u16,
        cmd: u8,
        handler: MatchHandler<M>,
        description: &'static str,
    ) -> Result<NetlinkSlot> {
        for (i, group) in groups.iter().enumerate() {
            if let Err(e) = self.broadcast_group_ref(*group) {
                for group in &groups[..=i] {
                    let _ = self.broadcast_group_unref(*group);
                }
                return Err(e);
            }
        }
        let mut c = self.0.callbacks.borrow_mut();
        let id = c.next_match;
        c.next_match += 1;
        c.matches.insert(
            0,
            Rc::new(MatchCallback {
                id,
                message_type,
                cmd,
                groups: groups.to_vec(),
                handler,
                description,
            }),
        );
        Ok(NetlinkSlot(Slot::Match(id)))
    }

    /// `sd_netlink_add_match()`: calls `handler` for notifications of this type, one of `RTM_NEW*` and `RTM_DEL*`.
    pub fn add_match(
        &self,
        message_type: u16,
        handler: MatchHandler<M>,
        description: &'static str,
    ) -> Result<NetlinkSlot> {
        self.check_pid()?;
        let groups: &[u32] = match message_type {
            RTM_NEWLINK | RTM_DELLINK => &[RTNLGRP_LINK],
            RTM_NEWADDR | RTM_DELADDR => &[RTNLGRP_IPV4_IFADDR, RTNLGRP_IPV6_IFADDR],
            RTM_NEWNEIGH | RTM_DELNEIGH => &[RTNLGRP_NEIGH],
            RTM_NEWROUTE | RTM_DELROUTE => &[RTNLGRP_IPV4_ROUTE, RTNLGRP_IPV6_ROUTE],
            RTM_NEWRULE | RTM_DELRULE => &[RTNLGRP_IPV4_RULE, RTNLGRP_IPV6_RULE],
            RTM_NEWNEXTHOP | RTM_DELNEXTHOP => &[RTNLGRP_NEXTHOP],
            RTM_NEWQDISC | RTM_DELQDISC | RTM_NEWTCLASS | RTM_DELTCLASS => &[RTNLGRP_TC],
            _ => return Err(Errno::EOPNOTSUPP),
        };
        self.add_match_internal(groups, message_type, 0, handler, description)
    }

    /// `sd_genl_add_match()`: calls `handler` for notifications to a multicast group of a family of generic netlink. A
    /// command of 0 stands for all.
    pub fn genl_add_match(
        &self,
        family_name: &str,
        multicast_group_name: &str,
        command: u8,
        handler: MatchHandler<M>,
        description: &'static str,
    ) -> Result<NetlinkSlot> {
        let (id, group) =
            self.genl_family_get_multicast_group(family_name, multicast_group_name)?;
        self.add_match_internal(&[group], id, command, handler, description)
    }

    /// Nothing if there is no callback for this reply, or not anymore.
    fn take_reply_callback(&self, serial: u32) -> Option<ReplyCallback<M>> {
        self.0.nl.0.reply_callbacks.borrow_mut().remove(&serial);
        let mut c = self.0.callbacks.borrow_mut();
        let r = c.replies.remove(&serial)?;
        c.timeouts.remove(&(r.timeout, serial));
        Some(r)
    }

    /// `netlink_slot_disconnect()`: the callback is not called anymore. Ignores one that is gone.
    pub fn disconnect(&self, slot: NetlinkSlot) {
        match slot.0 {
            Slot::Reply(serial) => drop(self.take_reply_callback(serial)),
            Slot::Match(id) => {
                let mut c = self.0.callbacks.borrow_mut();
                let Some(i) = c.matches.iter().position(|m| m.id == id) else {
                    return;
                };
                let m = c.matches.remove(i);
                drop(c);
                for group in &m.groups {
                    let _ = self.broadcast_group_unref(*group);
                }
            }
        }
    }

    fn process_timeout(&self, state: &mut M) -> bool {
        let Some((timeout, serial)) = self.0.callbacks.borrow().timeouts.first().copied() else {
            return false;
        };
        if timeout > now(libc::CLOCK_MONOTONIC) {
            return false;
        }
        let Some(r) = self.take_reply_callback(serial) else {
            return true;
        };
        let mut m = Message::new_synthetic_error(self, Errno::ETIMEDOUT, serial);
        if let Err(e) = (r.handler)(state, &mut m) {
            log_debug_errno!(
                e,
                "sd-netlink: timedout callback {}failed",
                quoted(r.description)
            );
        }
        true
    }

    fn process_reply(&self, state: &mut M, m: &mut Message) {
        let Some(r) = self.take_reply_callback(m.serial()) else {
            return;
        };
        if let Err(e) = (r.handler)(state, m) {
            log_debug_errno!(
                e,
                "sd-netlink: reply callback {}failed",
                quoted(r.description)
            );
        }
    }

    fn process_match(&self, state: &mut M, m: &mut Message) -> Result {
        let cmd = if self.protocol() == libc::NETLINK_GENERIC {
            self.genl_message_get_command(m)?
        } else {
            0
        };
        let matches = self.0.callbacks.borrow().matches.clone();
        for c in matches {
            if c.message_type != m.message_type()
                || (c.cmd != 0 && c.cmd != cmd)
                || !c.groups.contains(&m.multicast_group)
            {
                continue;
            }
            // An earlier one may have disconnected it.
            if !self
                .0
                .callbacks
                .borrow()
                .matches
                .iter()
                .any(|m| m.id == c.id)
            {
                continue;
            }
            match (c.handler)(state, m) {
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "sd-netlink: match callback {}failed",
                        quoted(c.description)
                    );
                    break;
                }
                Ok(true) => break,
                Ok(false) => m.rewind(self)?,
            }
        }
        Ok(())
    }

    /// `sd_netlink_process()`: deals with one message, or a request whose reply is late. Returns whether there was one.
    /// Not to be called by a callback, `EBUSY`.
    pub fn process(&self, state: &mut M) -> Result<bool> {
        self.check_pid()?;
        if self.0.processing.replace(true) {
            return Err(Errno::EBUSY);
        }
        let r = self.process_running(state);
        self.0.processing.set(false);
        r
    }

    fn process_running(&self, state: &mut M) -> Result<bool> {
        self.trim_ignored_serials();
        if self.process_timeout(state) {
            return Ok(true);
        }
        let Some(mut messages) = self.dispatch_rqueue()? else {
            return Ok(false);
        };
        let Some(m) = messages.first_mut() else {
            return Ok(false);
        };
        if m.is_broadcast() {
            self.process_match(state, m)?;
        } else {
            self.process_reply(state, m);
        }
        Ok(true)
    }

    /// `sd_netlink_get_events()`: what to wait for on the descriptor.
    pub fn get_events(&self) -> libc::c_short {
        if self.0.nl.0.rqueue.borrow().is_empty() {
            libc::POLLIN
        } else {
            0
        }
    }

    /// `sd_netlink_get_timeout()`: when [`Self::process`] has something to do even if nothing is received.
    pub fn get_timeout(&self) -> Option<Usec> {
        if !self.0.nl.0.rqueue.borrow().is_empty() {
            return Some(0);
        }
        self.0
            .callbacks
            .borrow()
            .timeouts
            .first()
            .map(|(timeout, _)| *timeout)
    }

    /// `sd_netlink_wait()`: waits until there may be something to [process](Self::process), for those without an event
    /// loop. Returns false after the timeout, but also if messages are queued already.
    pub fn wait(&self, timeout: Usec) -> Result<bool> {
        self.check_pid()?;
        if !self.0.nl.0.rqueue.borrow().is_empty() {
            return Ok(false);
        }
        let left = usec_sub_unsigned(
            self.get_timeout().unwrap_or(USEC_INFINITY),
            now(libc::CLOCK_MONOTONIC),
        );
        match fd_wait_for_event(self.as_fd(), libc::POLLIN, left.min(timeout)) {
            Err(e) if errno_is_transient(e) => Ok(true),
            r => r.map(|events| events != 0),
        }
    }
}

impl<M: HasEventLoop + 'static> EventNetlink<M> {
    fn prepare(&self, state: &mut M) -> Result {
        let Some((io, time)) = self.0.callbacks.borrow().sources else {
            return Ok(());
        };
        let event = state.event_loop();
        event.set_io_events(io, self.get_events() as u32)?;
        let until = self.get_timeout();
        if let Some(until) = until {
            event.set_time(time, until)?;
        }
        event.set_enabled(
            time,
            if until.is_some() {
                Enabled::OneShot
            } else {
                Enabled::Off
            },
        )
    }

    /// `sd_netlink_attach_event()`
    pub fn attach_event(&self, state: &mut M, priority: i64) -> Result {
        if self.0.callbacks.borrow().sources.is_some() {
            return Err(Errno::EBUSY);
        }
        let event = state.event_loop();
        let nl = self.clone();
        let io = event.add_io(
            self.as_fd().as_raw_fd(),
            0,
            Rc::new(move |m, _, _| nl.process(m).map(drop)),
        )?;
        let nl = self.clone();
        let time = event
            .add_time(
                libc::CLOCK_MONOTONIC,
                0,
                0,
                Rc::new(move |m, _, _| nl.process(m).map(drop)),
            )
            .inspect_err(|_| event.remove(io))?;
        self.0.callbacks.borrow_mut().sources = Some((io, time));
        self.configure_sources(state, (io, time), priority)
            .inspect_err(|_| self.detach_event(state))
    }

    fn configure_sources(
        &self,
        state: &mut M,
        (io, time): (SourceId, SourceId),
        priority: i64,
    ) -> Result {
        let event = state.event_loop();
        let nl = self.clone();
        event.set_prepare(io, Some(Rc::new(move |m, _, _| nl.prepare(m))))?;
        event.set_priority(io, priority)?;
        event.set_priority(time, priority)?;
        event.set_description(io, "netlink-receive-message");
        event.set_description(time, "netlink-timer");
        Ok(())
    }

    /// `sd_netlink_detach_event()`. To be called before the connection is dropped, since the loop has it otherwise.
    pub fn detach_event(&self, state: &mut M) {
        let sources = self.0.callbacks.borrow_mut().sources.take();
        if let Some((io, time)) = sources {
            state.event_loop().remove(io);
            state.event_loop().remove(time);
        }
    }
}

#[cfg(test)]
#[path = "tests/netlink_event.rs"]
mod tests;
