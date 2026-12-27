//! `sd-netlink.c`: the socket, and requests on it.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;
use std::sync::LazyLock;

use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::fd_move_above_stdio;
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::socket_util::{fd_increase_rxbuf, getsockopt_int, setsockopt_int, socket};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now, parse_sec, usec_add};
use sd_basic::{Errno, Result, log_debug_errno};

use crate::Message;
use crate::netlink_genl::GenericNetlinkFamily;

const NETLINK_DEFAULT_TIMEOUT_USEC: Usec = 25 * USEC_PER_SEC;

/// A connection to the kernel. Clones share the socket.
#[derive(Clone)]
pub struct Netlink(pub(crate) Rc<Inner>);

pub(crate) struct Inner {
    fd: OwnedFd,
    protocol: i32,
    /// Our address, which replies are sent to.
    pub(crate) port: u32,
    original_pid: u32,
    /// Of the next request.
    pub(crate) serial: Cell<u32>,
    /// What was received and nobody has taken yet: replies and notifications in the order of their arrival.
    pub(crate) rqueue: RefCell<VecDeque<Queued>>,
    /// The ID of the entry in the queue that has the reply to the request with a serial.
    pub(crate) rqueue_by_serial: RefCell<HashMap<u32, u64>>,
    pub(crate) next_queue_id: Cell<u64>,
    /// The parts of dumps that are not complete, by serial.
    pub(crate) partial: RefCell<HashMap<u32, Vec<Message>>>,
    /// Replies that nobody waits for anymore, by serial, and when to forget about them.
    pub(crate) ignored_serials: RefCell<HashMap<u32, Usec>>,
    /// The serials of the requests that somebody waits for with a callback.
    pub(crate) reply_callbacks: RefCell<HashSet<u32>>,
    pub(crate) receive_buffer: RefCell<Vec<u8>>,
    pub(crate) broadcast_group_refs: RefCell<HashMap<u32, u32>>,
    pub(crate) genl_families: RefCell<Vec<Rc<GenericNetlinkFamily>>>,
}

pub(crate) struct Queued {
    pub id: u64,
    /// Dumps have any number of messages, others one.
    pub messages: Vec<Message>,
}

pub(crate) fn timespan_to_timestamp(usec: Usec) -> Usec {
    static DEFAULT_TIMEOUT: LazyLock<Usec> = LazyLock::new(|| {
        let Some(e) = secure_getenv("SYSTEMD_NETLINK_DEFAULT_TIMEOUT") else {
            return NETLINK_DEFAULT_TIMEOUT_USEC;
        };
        parse_sec(&e).unwrap_or_else(|e| {
            log_debug_errno!(
                e,
                "sd-netlink: Failed to parse $SYSTEMD_NETLINK_DEFAULT_TIMEOUT environment variable, ignoring"
            );
            NETLINK_DEFAULT_TIMEOUT_USEC
        })
    });
    usec_add(
        now(libc::CLOCK_MONOTONIC),
        if usec == 0 { *DEFAULT_TIMEOUT } else { usec },
    )
}

impl Netlink {
    /// For messages about interfaces, addresses, routes and so on.
    pub fn open() -> Result<Self> {
        Self::open_family(libc::NETLINK_ROUTE)
    }

    /// `sd_genl_socket_open()`: for the messages of a family that is looked up by name.
    pub fn open_genl() -> Result<Self> {
        Self::open_family(libc::NETLINK_GENERIC)
    }

    /// `sd_nfnl_socket_open()`: for nftables.
    pub fn open_nfnl() -> Result<Self> {
        Self::open_family(libc::NETLINK_NETFILTER)
    }

    /// `sd_sock_diag_socket_open()`: for questions about sockets.
    pub fn open_sock_diag() -> Result<Self> {
        Self::open_family(libc::NETLINK_SOCK_DIAG)
    }

    fn open_family(family: i32) -> Result<Self> {
        let flags = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        Self::open_fd(fd_move_above_stdio(socket(
            libc::AF_NETLINK,
            flags,
            family,
        )?))
    }

    /// Takes a netlink socket that somebody else opened, and maybe bound.
    pub fn open_fd(fd: OwnedFd) -> Result<Self> {
        let protocol = getsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PROTOCOL)?;

        let options = [
            (libc::NETLINK_EXT_ACK, "NETLINK_EXT_ACK"),
            (libc::NETLINK_GET_STRICT_CHK, "NETLINK_GET_STRICT_CHK"),
        ];
        for (option, name) in options {
            if let Err(e) = setsockopt_int(fd.as_fd(), libc::SOL_NETLINK, option, 1) {
                log_debug_errno!(e, "sd-netlink: Failed to enable {name} option, ignoring");
            }
        }

        let port = crate::netlink_socket::socket_bind(fd.as_fd())?;
        let broadcast_group_refs = crate::netlink_socket::broadcast_groups_get(fd.as_fd())?;
        Ok(Self(Rc::new(Inner {
            port,
            fd,
            protocol,
            original_pid: std::process::id(),
            // Notifications have the number 0, which is avoided here. Beginning with the time makes it unlikely that
            // a socket which was passed to us still has replies to requests with our numbers.
            serial: Cell::new((now(libc::CLOCK_MONOTONIC) % Usec::from(u32::MAX)) as u32 + 1),
            rqueue: RefCell::default(),
            rqueue_by_serial: RefCell::default(),
            next_queue_id: Cell::default(),
            partial: RefCell::default(),
            ignored_serials: RefCell::default(),
            reply_callbacks: RefCell::default(),
            receive_buffer: RefCell::default(),
            broadcast_group_refs: RefCell::new(broadcast_group_refs),
            genl_families: RefCell::default(),
        })))
    }

    pub fn protocol(&self) -> i32 {
        self.0.protocol
    }

    /// `netlink_pid_changed()`: connections do not survive a fork, `ECHILD`.
    pub(crate) fn check_pid(&self) -> Result {
        if self.0.original_pid != std::process::id() {
            Err(Errno::ECHILD)
        } else {
            Ok(())
        }
    }

    pub fn increase_rxbuf(&self, size: usize) -> Result {
        self.check_pid()?;
        fd_increase_rxbuf(self.as_fd(), size).map(drop)
    }

    /// Whether there is a request with this number whose reply is not dealt with.
    fn serial_used(&self, serial: u32) -> bool {
        self.0.reply_callbacks.borrow().contains(&serial)
            || self.0.rqueue_by_serial.borrow().contains_key(&serial)
            || self.0.partial.borrow().contains_key(&serial)
    }

    /// `netlink_seal_message()`: gives the message its number. Afterwards it cannot be changed.
    pub(crate) fn seal_message(&self, message: &mut Message) -> u32 {
        let picked = loop {
            let picked = self.0.serial.get();
            self.0
                .serial
                .set(if picked == u32::MAX { 1 } else { picked + 1 });
            if !self.serial_used(picked) {
                break picked;
            }
        };
        message.seal(picked);
        picked
    }

    /// Returns the serial to [read](Self::read) the reply with.
    pub fn send(&self, message: &mut Message) -> Result<u32> {
        self.check_pid()?;
        if message.is_sealed() {
            return Err(Errno::EPERM);
        }
        let serial = self.seal_message(message);
        self.write_message(message)?;
        Ok(serial)
    }

    /// `sd_netlink_sendv()`: sends all messages at once, and returns their serials.
    pub fn sendv(&self, messages: &mut [Message]) -> Result<Vec<u32>> {
        self.check_pid()?;
        if messages.is_empty() {
            return Err(Errno::EINVAL);
        }
        if messages.iter().any(Message::is_sealed) {
            return Err(Errno::EPERM);
        }
        let serials = messages.iter_mut().map(|m| self.seal_message(m)).collect();
        self.write_messages(&*messages)?;
        Ok(serials)
    }

    pub(crate) fn trim_ignored_serials(&self) {
        let mut ignored = self.0.ignored_serials.borrow_mut();
        if !ignored.is_empty() {
            let now = now(libc::CLOCK_MONOTONIC);
            ignored.retain(|_, timeout| *timeout >= now);
        }
    }

    /// `sd_netlink_ignore_serial()`: drops the reply to the request, if there is one before the timeout.
    pub fn ignore_serial(&self, serial: u32, timeout: Usec) -> Result {
        self.check_pid()?;
        if serial == 0 {
            return Err(Errno::EINVAL);
        }
        self.trim_ignored_serials();
        self.0
            .ignored_serials
            .borrow_mut()
            .insert(serial, timespan_to_timestamp(timeout));
        Ok(())
    }

    /// Waits for the reply. That has several messages if it is a dump, and none if that finds nothing. The kernel's
    /// error is returned as ours.
    pub fn read(&self, serial: u32, timeout: Usec) -> Result<Vec<Message>> {
        self.check_pid()?;
        let until = timespan_to_timestamp(timeout);
        loop {
            if let Some(reply) = self.take_reply(serial) {
                let Some(first) = reply.first() else {
                    return Ok(reply);
                };
                first.errno()?;
                return Ok(if first.is_done() { Vec::new() } else { reply });
            }
            if self.receive()? {
                continue;
            }
            let left = match until {
                USEC_INFINITY => USEC_INFINITY,
                until => until.saturating_sub(now(libc::CLOCK_MONOTONIC)),
            };
            if left == 0 || fd_wait_for_event(self.as_fd(), libc::POLLIN, left)? == 0 {
                return Err(Errno::ETIMEDOUT);
            }
        }
    }

    /// Takes the reply out of the queue, before it is its turn.
    fn take_reply(&self, serial: u32) -> Option<Vec<Message>> {
        let id = self.0.rqueue_by_serial.borrow_mut().remove(&serial)?;
        let mut rqueue = self.0.rqueue.borrow_mut();
        let i = rqueue.iter().position(|q| q.id == id)?;
        rqueue.remove(i).map(|q| q.messages)
    }

    /// Sends the message and returns the reply, of a dump the first part. A timeout of 0 stands for the default.
    pub fn call(&self, message: &mut Message, timeout: Usec) -> Result<Option<Message>> {
        Ok(self.call_dump(message, timeout)?.into_iter().next())
    }

    /// Like [`Self::call`], with all parts of the reply.
    pub fn call_dump(&self, message: &mut Message, timeout: Usec) -> Result<Vec<Message>> {
        let serial = self.send(message)?;
        self.read(serial, timeout)
    }

    /// `sd_netlink_attach_filter()`: a classic BPF program that decides what is received. An empty one removes it.
    pub fn attach_filter(&self, filter: &[libc::sock_filter]) -> Result {
        let Ok(len) = u16::try_from(filter.len()) else {
            return Err(Errno::EINVAL);
        };
        let program = libc::sock_fprog {
            len,
            filter: filter.as_ptr().cast_mut(),
        };
        let option = if filter.is_empty() {
            libc::SO_DETACH_FILTER
        } else {
            libc::SO_ATTACH_FILTER
        };
        // SAFETY: the kernel copies the program, which is `len` instructions long.
        Errno::result(unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&self.0.fd),
                libc::SOL_SOCKET,
                option,
                (&raw const program).cast(),
                size_of_val(&program) as libc::socklen_t,
            )
        })
        .map(drop)
    }
}

impl AsFd for Netlink {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.fd.as_fd()
    }
}
