//! `netlink-socket.c`: receiving messages.

use std::collections::HashMap;
use std::io::IoSlice;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::sys::socket::{MsgFlags, NetlinkAddr, bind, sendto};
use sd_basic::errno::errno_is_transient;
use sd_basic::log::LOG_DEBUG;
use sd_basic::socket_util::{
    Sockaddr, cmsg_space, getsockname, netlink_socket_get_multicast_groups, recvmsg_safe,
    setsockopt_int,
};
use sd_basic::{Errno, Result, log_debug, log_full_errno_field};

use crate::linux::NLM_F_MULTI;
use crate::netlink_message::NLMSG_HDRLEN;
use crate::netlink_types::{NLMSG_DONE, NLMSG_NOOP, netlink_get_policy_set_and_header_size};
use crate::sd_netlink::Queued;
use crate::{Message, Netlink};

/// `struct nl_pktinfo`
const PKTINFO_SIZE: usize = 4;

const NETLINK_RQUEUE_MAX: usize = 64 * 1024;

/// Returns our address.
pub(crate) fn socket_bind(fd: BorrowedFd<'_>) -> Result<u32> {
    setsockopt_int(fd, libc::SOL_NETLINK, libc::NETLINK_PKTINFO, 1)?;
    match bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0)) {
        // It is bound already.
        Ok(()) | Err(Errno::EINVAL) => {}
        Err(e) => return Err(e),
    }
    match getsockname(fd)? {
        Sockaddr::Netlink { pid, .. } => Ok(pid),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

/// The multicast groups that a socket is in already, with one reference each.
pub(crate) fn broadcast_groups_get(fd: BorrowedFd<'_>) -> Result<HashMap<u32, u32>> {
    let groups = netlink_socket_get_multicast_groups(fd)?;
    let numbers = (0u32..).zip(&groups).flat_map(|(i, bits)| {
        (0..32)
            .filter(move |j| bits & 1 << j != 0)
            .map(move |j| i * 32 + j + 1)
    });
    Ok(numbers.map(|group| (group, 1)).collect())
}

/// Returns the size of the message and its multicast group. Nothing, without this being an error, if there is no
/// message or it is not from the kernel.
fn socket_recv_message(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    peek: bool,
) -> Result<Option<(usize, u32)>> {
    let control_size = cmsg_space(PKTINFO_SIZE);
    let flags = if peek {
        libc::MSG_PEEK | libc::MSG_TRUNC
    } else {
        0
    };
    let m = match recvmsg_safe(fd, buf, control_size, flags) {
        Ok(m) => m,
        Err(e) if errno_is_transient(e) => return Ok(None),
        Err(e) => {
            return Err(match e {
                Errno::ENOBUFS => {
                    log_full_errno_field!(LOG_DEBUG, e, "sd-netlink: kernel receive buffer overrun")
                }
                Errno::ECHRNG => {
                    log_full_errno_field!(LOG_DEBUG, e, "sd-netlink: got truncated control message")
                }
                Errno::EXFULL => {
                    log_full_errno_field!(LOG_DEBUG, e, "sd-netlink: got truncated payload message")
                }
                e => e,
            });
        }
    };

    if let Some(Sockaddr::Netlink { pid, .. }) = m.sender
        && pid != 0
    {
        log_debug!("sd-netlink: ignoring message from PID {pid}");
        if peek {
            // Take it off the queue. It does not matter that it is truncated by that.
            match recvmsg_safe(fd, buf, control_size, 0) {
                Err(e) if !matches!(e, Errno::ECHRNG | Errno::EXFULL) => return Err(e),
                _ => {}
            }
        }
        return Ok(None);
    }

    let group = m
        .find(libc::SOL_NETLINK, libc::NETLINK_PKTINFO)
        .and_then(|d| d.try_into().ok())
        .map_or(0, u32::from_ne_bytes);
    Ok(Some((m.size, group)).filter(|m| m.0 > 0))
}

/// The header fields that decide what happens to a message.
struct Header {
    len: usize,
    nlmsg_type: u16,
    flags: u16,
    seq: u32,
    pid: u32,
}

impl Header {
    /// `NLMSG_OK()`
    fn parse(data: &[u8]) -> Option<Self> {
        let (header, _) = data.split_first_chunk::<NLMSG_HDRLEN>()?;
        let u32_at = |at: usize| {
            u32::from_ne_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let u16_at = |at: usize| u16::from_ne_bytes([header[at], header[at + 1]]);
        let len = u32_at(0) as usize;
        (NLMSG_HDRLEN..=data.len()).contains(&len).then(|| Self {
            len,
            nlmsg_type: u16_at(4),
            flags: u16_at(6),
            seq: u32_at(8),
            pid: u32_at(12),
        })
    }
}

impl Netlink {
    pub(crate) fn write_message(&self, m: &Message) -> Result {
        sendto(
            self.as_fd().as_raw_fd(),
            m.data(),
            &NetlinkAddr::new(0, 0),
            MsgFlags::empty(),
        )
        .map(drop)
    }

    /// `socket_writev_message()`
    pub(crate) fn write_messages<'a>(
        &self,
        messages: impl IntoIterator<Item = &'a Message>,
    ) -> Result {
        let iovs: Vec<IoSlice<'_>> = messages
            .into_iter()
            .map(|m| IoSlice::new(m.data()))
            .collect();
        nix::sys::uio::writev(self, &iovs).map(drop)
    }

    /// `parse_message_one()`: nothing for messages that are not of interest.
    fn parse_message_one(&self, group: u32, hdr: &Header, data: &[u8]) -> Result<Option<Message>> {
        // Neither a notification nor for us.
        if group == 0 && hdr.pid != self.0.port {
            return Ok(None);
        }
        if hdr.nlmsg_type == NLMSG_NOOP {
            return Ok(None);
        }
        let header_size =
            match netlink_get_policy_set_and_header_size(self, hdr.nlmsg_type, hdr.flags) {
                Err(Errno::EOPNOTSUPP) => {
                    log_debug!(
                        "sd-netlink: ignored message with unknown type: {}",
                        hdr.nlmsg_type
                    );
                    return Ok(None);
                }
                r => r?.1,
            };
        if hdr.len < NLMSG_HDRLEN + header_size {
            log_debug!("sd-netlink: message is shorter than expected, dropping.");
            return Ok(None);
        }
        Message::new_received(self, &data[..hdr.len], group).map(Some)
    }

    /// `socket_broadcast_group_ref()`
    pub(crate) fn broadcast_group_ref(&self, group: u32) -> Result {
        let mut refs = self.0.broadcast_group_refs.borrow_mut();
        let n = refs.entry(group).or_default();
        *n += 1;
        if *n > 1 {
            return Ok(());
        }
        setsockopt_int(
            self.as_fd(),
            libc::SOL_NETLINK,
            libc::NETLINK_ADD_MEMBERSHIP,
            group as i32,
        )
    }

    /// `socket_broadcast_group_unref()`
    pub(crate) fn broadcast_group_unref(&self, group: u32) -> Result {
        let mut refs = self.0.broadcast_group_refs.borrow_mut();
        let Some(n) = refs.get_mut(&group) else {
            return Ok(());
        };
        *n -= 1;
        if *n > 0 {
            return Ok(());
        }
        refs.remove(&group);
        setsockopt_int(
            self.as_fd(),
            libc::SOL_NETLINK,
            libc::NETLINK_DROP_MEMBERSHIP,
            group as i32,
        )
    }

    /// `netlink_queue_received_message()`
    fn queue_received_message(&self, serial: u32, messages: Vec<Message>) -> Result {
        let Some(first) = messages.first() else {
            return Ok(());
        };
        if serial != 0
            && self
                .0
                .ignored_serials
                .borrow_mut()
                .remove(&serial)
                .is_some()
        {
            return Ok(());
        }
        let mut rqueue = self.0.rqueue.borrow_mut();
        if rqueue.len() >= NETLINK_RQUEUE_MAX {
            log_debug!("sd-netlink: exhausted the read queue size ({NETLINK_RQUEUE_MAX})");
            return Err(Errno::ENOBUFS);
        }

        let id = self.0.next_queue_id.get();
        self.0.next_queue_id.set(id + 1);
        if !first.is_broadcast() && serial != 0 {
            let mut by_serial = self.0.rqueue_by_serial.borrow_mut();
            if first.errno().is_err() && by_serial.remove(&serial).is_some() {
                log_debug!(
                    "sd-netlink: received error message with serial {serial}, but another message with the same \
                     serial is already stored in the read queue, replacing."
                );
            }
            let stored = *by_serial.entry(serial).or_insert(id);
            if stored != id && !first.is_error() {
                log_debug!(
                    "sd-netlink: received message with serial {serial}, but another message with the same serial is \
                     already stored in the read queue, ignoring."
                );
            }
        }
        rqueue.push_back(Queued { id, messages });
        Ok(())
    }

    /// `socket_read_message()`: reads one datagram, which may have several messages. Returns whether there is something
    /// new in the queue.
    pub(crate) fn receive(&self) -> Result<bool> {
        let mut buffer = self.0.receive_buffer.borrow_mut();

        // Find out the size first.
        let Some((size, _)) = socket_recv_message(self.as_fd(), &mut [], true)? else {
            return Ok(false);
        };
        if size > buffer.len() {
            buffer.resize(size, 0);
        }
        let Some((size, group)) = socket_recv_message(self.as_fd(), &mut buffer, false)? else {
            return Ok(false);
        };

        let mut data = &buffer[..size];
        if Header::parse(data).is_none() {
            log_debug!(
                "sd-netlink: received invalid message, discarding {size} bytes of incoming message"
            );
            return Ok(false);
        }
        let mut done = false;
        while let Some(hdr) = Header::parse(data) {
            if let Some(m) = self.parse_message_one(group, &hdr, data)? {
                if hdr.flags & NLM_F_MULTI == 0 {
                    self.queue_received_message(hdr.seq, vec![m])?;
                    done = true;
                } else if hdr.nlmsg_type == NLMSG_DONE {
                    let parts = self.0.partial.borrow_mut().remove(&hdr.seq);
                    self.queue_received_message(hdr.seq, parts.unwrap_or_else(|| vec![m]))?;
                    done = true;
                } else {
                    let mut partial = self.0.partial.borrow_mut();
                    if partial.len() >= NETLINK_RQUEUE_MAX && !partial.contains_key(&hdr.seq) {
                        log_debug!(
                            "sd-netlink: exhausted the partial read queue size ({NETLINK_RQUEUE_MAX})"
                        );
                        return Err(Errno::ENOBUFS);
                    }
                    partial.entry(hdr.seq).or_default().push(m);
                }
            }
            data = data.get(hdr.len.next_multiple_of(4)..).unwrap_or_default();
        }
        if !data.is_empty() {
            log_debug!(
                "sd-netlink: discarding trailing {} bytes of incoming message",
                data.len()
            );
        }
        Ok(done)
    }

    /// `dispatch_rqueue()`: the oldest message in the queue, or what can be received if there is none.
    pub(crate) fn dispatch_rqueue(&self) -> Result<Option<Vec<Message>>> {
        if self.0.rqueue.borrow().is_empty() {
            match self.receive() {
                // Some notifications are lost, there is nothing to be done about it.
                Err(Errno::ENOBUFS) => {
                    log_full_errno_field!(
                        LOG_DEBUG,
                        Errno::ENOBUFS,
                        "sd-netlink: Got ENOBUFS from netlink socket, ignoring."
                    );
                }
                r => {
                    r?;
                }
            }
        }
        let Some(q) = self.0.rqueue.borrow_mut().pop_front() else {
            return Ok(None);
        };
        if let Some(first) = q.messages.first() {
            let mut by_serial = self.0.rqueue_by_serial.borrow_mut();
            if by_serial.get(&first.serial()) == Some(&q.id) {
                by_serial.remove(&first.serial());
            }
        }
        Ok(Some(q.messages))
    }
}
