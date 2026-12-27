//! `src/journal/journald-sync.c`: finds out when everything that was sent before a request is processed.
//!
//! - For datagrams: when the time stamp of the last one is newer than the request.
//! - For streams: when as many bytes are read as were waiting then.
//! - For streams that were not accepted yet: when as many are accepted as were waiting then. Their number is what
//!   sock_diag says.
//! - For /dev/kmsg: by time stamp, on another clock.
//! - If nothing is left to do, by an event source of a lower priority. It is the safety net, too, since the clocks may
//!   jump.
//!
//! Datagram sockets have no way to tell how many bytes are waiting, and streams have no time stamps.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::io_util::fd_wait_for_event;
use sd_basic::socket_netlink::af_unix_get_qlen;
use sd_basic::time::{Usec, now};
use sd_basic::{Errno, Result, log_debug_errno, log_warning_errno};
use sd_event::{Fired, PRIORITY_NORMAL, SourceId};
use sd_varlink::Link;

use crate::manager::Manager;
use crate::stream::StreamId;
use crate::varlink::sync_req_varlink_reply;

pub type SyncReqId = u64;

/// How many bytes of a stream a request is still waiting for
pub struct StreamSyncReq {
    pub req: SyncReqId,
    pending_siocinq: u64,
}

pub struct SyncReq {
    pub link: Link<Option<SyncReqId>>,

    /// Whether to take the files offline when everything is processed.
    pub offline: bool,

    /// When the request was made, for datagrams
    realtime: Usec,
    /// The same for /dev/kmsg
    boottime: Usec,

    idle_event_source: Option<SourceId>,

    /// How many connections were waiting on the stream socket
    pending_rqlen: u32,

    streams: BTreeSet<StreamId>,

    in_realtime_queue: bool,
    in_boottime_queue: bool,
}

/// The requests, newest last, and those that wait for datagrams or /dev/kmsg by time
#[derive(Default)]
pub struct SyncReqs {
    reqs: BTreeMap<SyncReqId, SyncReq>,
    next_id: SyncReqId,
    realtime_queue: BTreeSet<(Usec, SyncReqId)>,
    boottime_queue: BTreeSet<(Usec, SyncReqId)>,
}

impl SyncReqs {
    pub fn get_mut(&mut self, id: SyncReqId) -> Option<&mut SyncReq> {
        self.reqs.get_mut(&id)
    }
}

/// The other side of `StreamSyncReq`, for when the stream or its counter is gone.
pub fn sync_req_drop_stream(m: &mut Manager, req: SyncReqId, stream: StreamId) {
    if let Some(r) = m.sync_reqs.reqs.get_mut(&req) {
        r.streams.remove(&stream);
    }
}

/// Subtracts from the counter that the request has for the stream. This may complete the request.
pub fn stream_sync_req_advance_revalidate(
    m: &mut Manager,
    stream: StreamId,
    req: SyncReqId,
    p: u64,
) {
    let Some(s) = m.stdout_streams.get_mut(&stream) else {
        return;
    };
    let Some(i) = s.stream_sync_reqs.iter().position(|ssr| ssr.req == req) else {
        return;
    };
    let ssr = &mut s.stream_sync_reqs[i];
    if p < ssr.pending_siocinq {
        ssr.pending_siocinq -= p;
        return;
    }
    s.stream_sync_reqs.remove(i);
    sync_req_drop_stream(m, req, stream);
    sync_req_revalidate(m, req);
}

/// Whether more than what was seen so far is waiting on the socket.
fn is_pending(fd: &Option<OwnedFd>, last: Usec, request: Usec, what: &str) -> bool {
    let Some(fd) = fd.as_ref().filter(|_| last < request) else {
        return false;
    };
    match fd_wait_for_event(fd.as_fd(), libc::POLLIN, 0) {
        Ok(revents) => revents != 0,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to determine pending IO events of {what}, ignoring"
            );
            false
        }
    }
}

fn sync_req_is_complete(m: &mut Manager, id: SyncReqId) -> bool {
    let SyncReqs {
        reqs,
        realtime_queue,
        boottime_queue,
        ..
    } = &mut m.sync_reqs;
    let Some(req) = reqs.get_mut(&id) else {
        return false;
    };

    // If the clock was set back this would take long otherwise.
    let n = now(libc::CLOCK_REALTIME);
    if n < req.realtime {
        if req.in_realtime_queue {
            realtime_queue.remove(&(req.realtime, id));
            realtime_queue.insert((n, id));
        }
        req.realtime = n;
    }

    if req.in_realtime_queue {
        if is_pending(
            &m.native_fd,
            m.native_timestamp,
            req.realtime,
            "native socket",
        ) || is_pending(
            &m.syslog_fd,
            m.syslog_timestamp,
            req.realtime,
            "syslog socket",
        ) {
            return false;
        }
        req.in_realtime_queue = false;
        realtime_queue.remove(&(req.realtime, id));
    }

    if req.in_boottime_queue {
        if is_pending(
            &m.dev_kmsg_fd,
            m.dev_kmsg_timestamp,
            req.boottime,
            "/dev/kmsg file descriptor",
        ) {
            return false;
        }
        req.in_boottime_queue = false;
        boottime_queue.remove(&(req.boottime, id));
    }

    req.streams.is_empty() && req.pending_rqlen == 0
}

/// Removes the request without a reply, and returns it.
pub fn sync_req_free(m: &mut Manager, id: SyncReqId) -> Option<SyncReq> {
    let mut req = m.sync_reqs.reqs.remove(&id)?;
    m.sync_reqs.realtime_queue.remove(&(req.realtime, id));
    m.sync_reqs.boottime_queue.remove(&(req.boottime, id));
    m.event.drop_source(&mut req.idle_event_source);
    for stream in &req.streams {
        if let Some(s) = m.stdout_streams.get_mut(stream) {
            s.stream_sync_reqs.retain(|ssr| ssr.req != id);
        }
    }
    Some(req)
}

fn sync_req_add_stream(m: &mut Manager, id: SyncReqId, stream: StreamId) {
    let (Some(req), Some(ss)) = (
        m.sync_reqs.reqs.get_mut(&id),
        m.stdout_streams.get_mut(&stream),
    ) else {
        return;
    };

    let mut v: libc::c_int = 0;
    // SAFETY: SIOCINQ, which is FIONREAD, stores an int.
    let r = unsafe { libc::ioctl(ss.fd.as_raw_fd(), libc::FIONREAD, &raw mut v) };
    if let Err(e) = Errno::result(r) {
        log_debug_errno!(e, "Failed to issue SIOCINQ on stream socket, ignoring");
    }
    if v > 0 {
        ss.stream_sync_reqs.insert(
            0,
            StreamSyncReq {
                req: id,
                pending_siocinq: v as u64,
            },
        );
        req.streams.insert(stream);
    }
}

pub fn sync_req_new(m: &mut Manager, link: Link<Option<SyncReqId>>) -> Result<SyncReqId> {
    let id = m.sync_reqs.next_id;
    m.sync_reqs.next_id += 1;

    let mut req = SyncReq {
        link,
        offline: false,
        realtime: now(libc::CLOCK_REALTIME),
        boottime: now(libc::CLOCK_BOOTTIME),
        idle_event_source: None,
        pending_rqlen: 0,
        streams: BTreeSet::new(),
        in_realtime_queue: m.native_event_source.is_some() || m.syslog_event_source.is_some(),
        in_boottime_queue: m.dev_kmsg_event_source.is_some(),
    };

    let on_idle = Rc::new(move |m: &mut Manager, _: SourceId, _: Fired| {
        sync_req_varlink_reply(m, id);
        Ok(())
    });
    let source = m.event.add_defer(on_idle)?;
    req.idle_event_source = Some(source);
    if let Err(e) = m.event.set_priority(source, PRIORITY_NORMAL + 15) {
        m.event.remove(source);
        return Err(e);
    }
    m.event.set_description(source, "deferred-sync");

    if req.in_realtime_queue {
        m.sync_reqs.realtime_queue.insert((req.realtime, id));
    }
    if req.in_boottime_queue {
        m.sync_reqs.boottime_queue.insert((req.boottime, id));
    }
    m.sync_reqs.reqs.insert(id, req);

    let streams: Vec<_> = m.stdout_streams.keys().rev().copied().collect();
    for stream in streams {
        sync_req_add_stream(m, id, stream);
    }

    if let (Some(fd), Some(req)) = (&m.stdout_fd, m.sync_reqs.reqs.get_mut(&id)) {
        match af_unix_get_qlen(fd.as_fd()) {
            Ok(n) => req.pending_rqlen = n,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine current incoming queue length, ignoring"
                );
            }
        }
    }
    Ok(id)
}

/// Counts one connection down that was accepted, unless there are even less than that by now.
fn sync_req_advance_rqlen_revalidate(
    m: &mut Manager,
    id: SyncReqId,
    current_rqlen: u32,
    ss: Option<StreamId>,
) {
    let Some(req) = m.sync_reqs.reqs.get(&id).filter(|r| r.pending_rqlen > 0) else {
        return;
    };
    let n = current_rqlen.min(req.pending_rqlen - 1);

    if let Some(ss) = ss {
        sync_req_add_stream(m, id, ss);
    }
    if let Some(req) = m.sync_reqs.reqs.get_mut(&id) {
        req.pending_rqlen = n;
    }
    sync_req_revalidate(m, id);
}

/// To be called whenever a connection was accepted, with the stream that it became.
pub fn manager_notify_stream(m: &mut Manager, stream: Option<StreamId>) {
    let ids: Vec<_> = m
        .sync_reqs
        .reqs
        .iter()
        .rev()
        .filter(|(_, r)| r.pending_rqlen > 0)
        .map(|(id, _)| *id)
        .collect();
    if ids.is_empty() {
        return;
    }

    let r = m
        .stdout_fd
        .as_ref()
        .ok_or(Errno::EBADF)
        .and_then(|fd| af_unix_get_qlen(fd.as_fd()));
    let current_qlen = r.unwrap_or_else(|e| {
        log_warning_errno!(
            e,
            "Failed to determine current AF_UNIX stream socket pending connections, ignoring"
        );
        u32::MAX
    });
    for id in ids {
        sync_req_advance_rqlen_revalidate(m, id, current_qlen, stream);
    }
}

/// Replies to the client if the request is complete now, which is the end of the request.
pub fn sync_req_revalidate(m: &mut Manager, id: SyncReqId) -> bool {
    let complete = sync_req_is_complete(m, id);
    if complete {
        sync_req_varlink_reply(m, id);
    }
    complete
}

/// After a datagram or a message of the kernel was processed
pub fn sync_req_revalidate_by_timestamp(m: &mut Manager) {
    while let Some((_, id)) = m.sync_reqs.realtime_queue.first().copied() {
        if !sync_req_revalidate(m, id) {
            break;
        }
    }
    while let Some((_, id)) = m.sync_reqs.boottime_queue.first().copied() {
        if !sync_req_revalidate(m, id) {
            break;
        }
    }
}
