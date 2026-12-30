//! DNS by TCP, with or without TLS. Streams are used by transactions for lookups in DNS and LLMNR, and by LLMNR and the stub, who
//! accept them.

use std::collections::VecDeque;
use std::io::IoSlice;

use sd_basic::errno::{errno_is_not_supported, errno_is_transient};
use sd_basic::memory_util::Plain;
use sd_basic::socket_address::{
    Sockaddr, connect, getpeername, getsockname, getsockopt_int, sockaddr_in_addr, sockaddr_port,
};
use sd_basic::socket_util::{cmsg_space, socket_set_unicast_if};
use sd_dns::dns_packet::{DNS_PACKET_HEADER_SIZE, dns_packet_new_from_data};

use crate::dns_server::{dns_server_unref, dns_server_unref_stream};
use crate::dns_stub::DnsStubListenerExtra;
use crate::dnstls::{
    DnsTlsStreamData, dnstls_stream_free, dnstls_stream_on_io, dnstls_stream_read,
    dnstls_stream_shutdown, dnstls_stream_writev,
};
use crate::manager::{EXTRA_CMSG_SPACE, manager_find_ifindex};
use crate::prelude::*;

const DNS_STREAMS_MAX: u32 = 128;

const DNS_QUERIES_PER_STREAM: usize = 32;

/// For establishing a connection.
pub const DNS_STREAM_DEFAULT_TIMEOUT_USEC: Usec = 10 * USEC_PER_SEC;

/// The stub is more patient with those that connect to it than we are with others.
pub const DNS_STREAM_STUB_TIMEOUT_USEC: Usec = 30 * USEC_PER_SEC;

pub const DNS_STREAM_OPPORTUNISTIC_TLS_TIMEOUT_USEC: Usec = 3 * USEC_PER_SEC;

/// Once nothing happens anymore.
pub const DNS_STREAM_ESTABLISHED_TIMEOUT_USEC: Usec = 10 * USEC_PER_SEC;

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLOUT: u32 = libc::EPOLLOUT as u32;
const EPOLLERR: u32 = libc::EPOLLERR as u32;
const EPOLLHUP: u32 = libc::EPOLLHUP as u32;
const EPOLLRDHUP: u32 = libc::EPOLLRDHUP as u32;

const LOOPBACK_IFINDEX: i32 = 1;

/// `IP_PKTOPTIONS` and `IPV6_2292PKTOPTIONS`, which libc does not have.
const IP_PKTOPTIONS: i32 = 9;
const IPV6_2292PKTOPTIONS: i32 = 6;

/// How many bytes before a packet tell its size.
const SIZE_SIZE: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsStreamType {
    /// To a server of classic DNS.
    Lookup,
    LlmnrSend,
    LlmnrRecv,
    /// From a client.
    Stub,
}

/// A flag of [`dns_stream_writev`]: these bytes are encrypted already.
pub const DNS_STREAM_WRITE_TLS_DATA: u32 = 1;

/// An error stops the stream from being watched.
pub type DnsStreamOnPacket = fn(&mut Manager, &Rc<DnsStream>, &Rc<DnsPacket>) -> Result;

/// The error is `None` if all went well. This has to give back the reference that [`dns_stream_new`] returned, if nobody else has
/// it.
pub type DnsStreamOnComplete = fn(&mut Manager, &Rc<DnsStream>, Option<Errno>) -> Result;

pub struct DnsStream {
    /// Whoever keeps a stream calls [`dns_stream_ref`] and [`dns_stream_unref`], as in C. Other clones of the `Rc` do not count.
    pub n_ref: Cell<u32>,

    pub type_: DnsStreamType,
    pub protocol: DnsProtocol,

    /// `None` once the stream is stopped.
    pub fd: RefCell<Option<OwnedFd>>,
    pub peer: RefCell<Option<Sockaddr>>,
    pub local: RefCell<Option<Sockaddr>>,
    pub ifindex: Cell<i32>,
    pub ttl: Cell<u32>,
    pub identified: Cell<bool>,
    /// At least one, which matters for LLMNR.
    pub packet_received: Cell<bool>,
    pub requested_events: Cell<u32>,

    /// Where to connect to with the first data, `None` if there is a connection.
    pub tfo_address: RefCell<Option<Sockaddr>>,

    pub dnstls_data: DnsTlsStreamData,
    pub dnstls_events: Cell<u32>,

    pub io_event_source: Cell<Option<SourceId>>,
    pub timeout_event_source: Cell<Option<SourceId>>,

    pub write_packet: Ptr<DnsPacket>,
    /// Including the bytes with the size.
    pub n_written: Cell<usize>,
    pub write_queue: RefCell<VecDeque<Rc<DnsPacket>>>,

    /// What was read of the next packet, including the bytes with the size.
    read_buffer: RefCell<Vec<u8>>,
    /// When we knew the size of that packet.
    read_timestamp: Cell<Usec>,

    pub on_packet: Cell<DnsStreamOnPacket>,
    pub complete: Cell<Option<DnsStreamOnComplete>>,

    /// Used by transactions.
    pub transactions: List<DnsTransaction>,
    pub server: Ptr<DnsServer>,
    /// Used by the stub.
    pub queries: PtrSet<DnsQuery>,

    pub encrypted: Cell<bool>,

    pub stub_listener_extra: Ptr<DnsStubListenerExtra>,
}

fn dns_stream_stop(m: &mut Manager, s: &Rc<DnsStream>) {
    event_source_disable_unref(m.event_loop(), &s.io_event_source);
    event_source_disable_unref(m.event_loop(), &s.timeout_event_source);
    s.fd.take();

    // It is of no use for the server any more.
    dns_stream_detach(m, s);
}

fn dns_stream_update_io(m: &mut Manager, s: &Rc<DnsStream>) -> Result {
    let mut f = 0;

    if s.write_packet
        .get()
        .is_some_and(|p| s.n_written.get() < SIZE_SIZE + p.size())
    {
        f |= EPOLLOUT;
    } else {
        let next = s.write_queue.borrow_mut().pop_front();
        if next.is_some() {
            s.write_packet.set(next);
            s.n_written.set(0);
            f |= EPOLLOUT;
        }
    }

    // Unless there are too many parallel queries on this connection already.
    if s.queries.len() < DNS_QUERIES_PER_STREAM {
        f |= EPOLLIN;
    }

    s.requested_events.set(f);

    // TLS may want something else, for a handshake or for closing the connection.
    if s.dnstls_events.get() != 0 {
        f = s.dnstls_events.get();
    }

    let source = s.io_event_source.get().ok_or(Errno::EINVAL)?;
    m.event_loop().set_io_events(source, f)
}

/// There is no error in the case that we sent and received exactly one packet, as a client of LLMNR.
fn dns_stream_complete(m: &mut Manager, s: &Rc<DnsStream>, error: Option<Errno>) -> Result {
    let protected = dns_stream_ref(s);

    if !s.encrypted.get() || dnstls_stream_shutdown(s, error) != Err(Errno::EAGAIN) {
        dns_stream_stop(m, s);
    }

    dns_stream_detach(m, s);

    if let Some(complete) = s.complete.get() {
        let _ = complete(m, s, error);
    } else {
        dns_stream_unref(m, s.clone());
    }

    dns_stream_unref(m, protected);
    Ok(())
}

/// The interface and the TTL of the last packets, from the options of the socket.
fn read_pktoptions(s: &DnsStream, fd: BorrowedFd<'_>, ipv6: bool) -> Result {
    const SPACE: usize = cmsg_space(size_of::<libc::in6_pktinfo>())
        + cmsg_space(size_of::<i32>())
        + EXTRA_CMSG_SPACE;
    let mut control = [0u64; SPACE.div_ceil(8)];
    let mut size = size_of_val(&control) as libc::socklen_t;
    let (level, optname) = if ipv6 {
        (libc::IPPROTO_IPV6, IPV6_2292PKTOPTIONS)
    } else {
        (libc::IPPROTO_IP, IP_PKTOPTIONS)
    };

    // SAFETY: the kernel writes no more bytes than the size says, which is that of the buffer.
    Errno::result(unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            level,
            optname,
            control.as_mut_ptr().cast(),
            &raw mut size,
        )
    })?;

    // SAFETY: all zeroes is valid, it means that there is no address and no data.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_control = control.as_mut_ptr().cast();
    mh.msg_controllen = size as _;

    // SAFETY: this many bytes were written to the buffer, and they are control messages.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const mh) };
    while !cmsg.is_null() {
        // SAFETY: it is not NULL, so the whole header is in the buffer, which is aligned for it and does not change any more.
        let c = unsafe { &*cmsg };
        // SAFETY: only calculates with a number.
        let header_size = unsafe { libc::CMSG_LEN(0) } as usize;
        let len = (c.cmsg_len as usize).saturating_sub(header_size);
        // SAFETY: the data begins after the header, which is in the buffer.
        let data = unsafe { libc::CMSG_DATA(cmsg) };
        // SAFETY: the kernel only writes complete messages, so all of what the header says is in the buffer.
        let data = unsafe { std::slice::from_raw_parts(data, len) };
        match (c.cmsg_level, c.cmsg_type) {
            (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) => {
                if let Some(i) = libc::in6_pktinfo::from_bytes(data)
                    && s.ifindex.get() <= 0
                {
                    s.ifindex.set(i.ipi6_ifindex as i32);
                }
            }
            (libc::IPPROTO_IP, libc::IP_PKTINFO) => {
                if let Some(i) = libc::in_pktinfo::from_bytes(data)
                    && s.ifindex.get() <= 0
                {
                    s.ifindex.set(i.ipi_ifindex);
                }
            }
            (libc::IPPROTO_IPV6, libc::IPV6_HOPLIMIT) | (libc::IPPROTO_IP, libc::IP_TTL) => {
                if let Some(ttl) = libc::c_int::from_bytes(data) {
                    s.ttl.set(ttl as u32);
                }
            }
            _ => (),
        }
        // SAFETY: the header refers to the same buffer as above, and `cmsg` to a message in it.
        cmsg = unsafe { libc::CMSG_NXTHDR(&raw const mh, cmsg) };
    }
    Ok(())
}

fn scope_id(sa: &Sockaddr) -> i32 {
    if let Sockaddr::Inet6(sa) = sa {
        sa.scope_id() as i32
    } else {
        0
    }
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts this as well: both ends of a socket have the same family"
)]
fn dns_stream_identify(m: &Manager, s: &DnsStream) -> Result {
    if s.identified.get() {
        return Ok(());
    }
    let fd = s.fd.borrow();
    let fd = fd.as_ref().ok_or(Errno::EBADF)?.as_fd();

    let local = getsockname(fd)?;
    if s.ifindex.get() <= 0 {
        s.ifindex.set(scope_id(&local));
    }
    let peer = getpeername(fd)?;
    if s.ifindex.get() <= 0 {
        s.ifindex.set(scope_id(&peer));
    }
    let family = local.family();
    assert_eq!(
        family,
        peer.family(),
        "the two ends of a connection have different families"
    );

    let address = sockaddr_in_addr(&local).ok_or(Errno::EAFNOSUPPORT)?;
    s.local.replace(Some(local));
    s.peer.replace(Some(peer));

    read_pktoptions(s, fd, family == AF_INET6)?;

    // The kernel says so of connections from the local host, for which there is no routing. That tells nothing.
    if s.ifindex.get() == LOOPBACK_IFINDEX {
        s.ifindex.set(0);
    }

    // Else look for the first interface with this address.
    if s.ifindex.get() <= 0 {
        s.ifindex.set(manager_find_ifindex(m, address));
    }

    if s.protocol == DnsProtocol::Llmnr
        && s.ifindex.get() > 0
        && let Err(e) = socket_set_unicast_if(fd, family, s.ifindex.get())
    {
        log_debug_errno!(e, "Failed to invoke IP_UNICAST_IF/IPV6_UNICAST_IF");
    }

    s.identified.set(true);
    Ok(())
}

pub fn dns_stream_writev(s: &DnsStream, iov: &[IoSlice<'_>], flags: u32) -> Result<usize> {
    if s.encrypted.get() && flags & DNS_STREAM_WRITE_TLS_DATA == 0 {
        return dnstls_stream_writev(s, iov);
    }

    let fd = s.fd.borrow();
    let fd = fd.as_ref().ok_or(Errno::EBADF)?.as_fd();

    let Some(address) = s.tfo_address.borrow().clone() else {
        return nix::sys::uio::writev(fd, iov);
    };

    let mut raw = address.to_raw();
    // SAFETY: all zeroes is valid, it means that there is no address and no data.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_name = raw.as_mut_ptr().cast();
    hdr.msg_namelen = raw.len();
    hdr.msg_iov = iov.as_ptr().cast_mut().cast();
    hdr.msg_iovlen = iov.len() as _;
    // SAFETY: the header refers to the address and to the data, which outlive the call. IoSlice has the layout of iovec.
    let r =
        Errno::result(unsafe { libc::sendmsg(fd.as_raw_fd(), &raw const hdr, libc::MSG_FASTOPEN) });
    match r {
        Ok(n) => {
            s.tfo_address.take();
            Ok(n as usize)
        }
        // Whatever comes of it, the caller tries again once the connection is there.
        Err(e) if errno_is_not_supported(e) => {
            s.tfo_address.take();
            match connect(fd, &address) {
                Err(e) if e != Errno::EINPROGRESS => Err(e),
                _ => Err(Errno::EAGAIN),
            }
        }
        Err(Errno::EINPROGRESS) => Err(Errno::EAGAIN),
        Err(e) => Err(e),
    }
}

fn dns_stream_read(s: &DnsStream, buf: &mut [u8]) -> Result<usize> {
    if s.encrypted.get() {
        return dnstls_stream_read(s, buf);
    }
    let fd = s.fd.borrow();
    nix::unistd::read(fd.as_ref().ok_or(Errno::EBADF)?, buf)
}

/// Appends up to `n` bytes to the buffer. 0 is the end of the stream.
fn dns_stream_read_more(s: &DnsStream, n: usize) -> Result<usize> {
    let mut buffer = s.read_buffer.borrow_mut();
    let size = buffer.len();
    buffer.resize(size + n, 0);
    let r = dns_stream_read(s, &mut buffer[size..]);
    buffer.truncate(size + r.unwrap_or(0));
    r
}

/// The size of the packet that is being read, once that is known.
fn dns_stream_read_size(s: &DnsStream) -> Option<usize> {
    match s.read_buffer.borrow()[..] {
        [a, b, ..] => Some(u16::from_be_bytes([a, b]).into()),
        _ => None,
    }
}

/// `None` if it is not complete. `dns_stream_update_io()` has to be called afterwards, to go on reading.
fn dns_stream_take_read_packet(s: &DnsStream) -> Result<Option<Rc<DnsPacket>>> {
    let Some(size) = dns_stream_read_size(s) else {
        return Ok(None);
    };
    if s.read_buffer.borrow().len() < SIZE_SIZE + size {
        return Ok(None);
    }

    let mut data = s.read_buffer.take();
    data.drain(..SIZE_SIZE);
    let mut p = dns_packet_new_from_data(s.protocol, data)?;

    let (peer, local) = (s.peer.borrow(), s.local.borrow());
    let (Some(peer), Some(local)) = (&*peer, &*local) else {
        return Err(Errno::ENOTCONN);
    };
    p.ipproto = libc::IPPROTO_TCP;
    p.family = peer.family();
    p.ttl = s.ttl.get();
    p.ifindex = [s.ifindex.get(), scope_id(peer), scope_id(local)]
        .into_iter()
        .find(|i| *i != 0)
        .unwrap_or(0);
    p.timestamp = s.read_timestamp.get();
    p.sender = sockaddr_in_addr(peer);
    p.sender_port = sockaddr_port(peer)? as u16;
    p.destination = sockaddr_in_addr(local);
    p.destination_port = sockaddr_port(local)? as u16;
    Ok(Some(Rc::new(p)))
}

/// What there is to read, one packet after the other. Returns whether the stream goes on, which it does not when it was completed.
fn dns_stream_read_packets(
    m: &mut Manager,
    s: &Rc<DnsStream>,
    progressed: &mut bool,
) -> Result<bool> {
    loop {
        let n_read = s.read_buffer.borrow().len();
        if n_read < SIZE_SIZE {
            match dns_stream_read_more(s, SIZE_SIZE - n_read) {
                Err(e) if errno_is_transient(e) => return Ok(true),
                Err(e) => return dns_stream_complete(m, s, Some(e)).map(|()| false),
                Ok(0) => {
                    return dns_stream_complete(m, s, Some(Errno::ECONNRESET)).map(|()| false);
                }
                Ok(_) => *progressed = true,
            }
            s.read_timestamp.set(m.now(CLOCK_BOOTTIME));
        }

        let Some(size) = dns_stream_read_size(s) else {
            continue;
        };
        if size < DNS_PACKET_HEADER_SIZE {
            return dns_stream_complete(m, s, Some(Errno::EBADMSG)).map(|()| false);
        }

        let missing = SIZE_SIZE + size - s.read_buffer.borrow().len();
        if missing > 0 {
            match dns_stream_read_more(s, missing) {
                Err(e) if errno_is_transient(e) => return Ok(true),
                Err(e) => return dns_stream_complete(m, s, Some(e)).map(|()| false),
                Ok(0) => {
                    return dns_stream_complete(m, s, Some(Errno::ECONNRESET)).map(|()| false);
                }
                Ok(_) => (),
            }
        }

        let p = match dns_stream_take_read_packet(s) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(e) => return dns_stream_complete(m, s, Some(e)).map(|()| false),
        };
        s.on_packet.get()(m, s, &p)?;

        if let Err(e) = dns_stream_update_io(m, s) {
            return dns_stream_complete(m, s, Some(e)).map(|()| false);
        }
        s.packet_received.set(true);

        if s.requested_events.get() & EPOLLIN == 0 {
            return Ok(true);
        }
    }
}

fn on_stream_io(m: &mut Manager, s: &Rc<DnsStream>, revents: u32) -> Result {
    let protected = dns_stream_ref(s);
    let r = dns_stream_process_io(m, s, revents);
    dns_stream_unref(m, protected);
    r
}

fn dns_stream_process_io(m: &mut Manager, s: &Rc<DnsStream>, revents: u32) -> Result {
    let mut progressed = false;

    if s.encrypted.get() {
        match dnstls_stream_on_io(m, s, revents) {
            Ok(true) => return Ok(()),
            Ok(false) => (),
            Err(Errno::EAGAIN) => return dns_stream_update_io(m, s),
            Err(e) => return dns_stream_complete(m, s, Some(e)),
        }
        dns_stream_update_io(m, s)?;
    }

    // Only once there is a connection.
    if s.tfo_address.borrow().is_none()
        && let Err(e) = dns_stream_identify(m, s)
    {
        return dns_stream_complete(m, s, Some(e));
    }

    if revents & EPOLLERR != 0 {
        let error = {
            let fd = s.fd.borrow();
            fd.as_ref()
                .and_then(|fd| getsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_ERROR).ok())
        };
        if let Some(error) = error {
            let error = (error != 0).then(|| Errno::from_raw(error));
            return dns_stream_complete(m, s, error);
        }
    }

    if revents & EPOLLOUT != 0
        && let Some(p) = s.write_packet.get()
        && s.n_written.get() < SIZE_SIZE + p.size()
    {
        let size = (p.size() as u16).to_be_bytes();
        let mut iov = [IoSlice::new(&size), IoSlice::new(p.data())];
        let mut slices = &mut iov[..];
        IoSlice::advance_slices(&mut slices, s.n_written.get());

        match dns_stream_writev(s, slices, 0) {
            Ok(n) => {
                progressed = true;
                s.n_written.set(s.n_written.get() + n);
            }
            Err(e) if errno_is_transient(e) => (),
            Err(e) => return dns_stream_complete(m, s, Some(e)),
        }

        // Then there may be another one, or else no need to wait for EPOLLOUT.
        if s.n_written.get() >= SIZE_SIZE + p.size()
            && let Err(e) = dns_stream_update_io(m, s)
        {
            return dns_stream_complete(m, s, Some(e));
        }
    }

    // We cannot tell where a packet came from before the peer is identified.
    if s.identified.get()
        && revents & (EPOLLIN | EPOLLHUP | EPOLLRDHUP) != 0
        && !dns_stream_read_packets(m, s, &mut progressed)?
    {
        return Ok(());
    }

    // One packet in each direction is all there is in LLMNR.
    if s.type_ == DnsStreamType::LlmnrSend
        && s.packet_received.get()
        && s.requested_events.get() & EPOLLOUT == 0
    {
        return dns_stream_complete(m, s, None);
    }

    if progressed
        && let Some(source) = s.timeout_event_source.get()
        && let Err(e) = m
            .event_loop()
            .set_time_relative(source, DNS_STREAM_ESTABLISHED_TIMEOUT_USEC)
    {
        log_warning_errno!(e, "Couldn't restart TCP connection timeout, ignoring");
    }

    Ok(())
}

fn dns_stream_free(m: &mut Manager, s: &Rc<DnsStream>) {
    dns_stream_stop(m, s);

    m.dns_streams.remove(s);
    m.n_dns_streams[s.type_ as usize] -= 1;

    if s.encrypted.get() {
        dnstls_stream_free(s);
    }

    s.write_queue.take();
    s.write_packet.take();
    s.read_buffer.take();
    if let Some(server) = s.server.take() {
        dns_server_unref(m, server);
    }
}

/// The caller gets the only reference. A stream without a handler `complete` gives it back itself when it is done, so that the caller
/// must not do so.
#[allow(clippy::too_many_arguments)]
pub fn dns_stream_new(
    m: &mut Manager,
    type_: DnsStreamType,
    protocol: DnsProtocol,
    fd: OwnedFd,
    tfo_address: Option<&Sockaddr>,
    on_packet: DnsStreamOnPacket,
    complete: Option<DnsStreamOnComplete>,
    connect_timeout_usec: Usec,
) -> Result<Rc<DnsStream>> {
    if m.n_dns_streams[type_ as usize] > DNS_STREAMS_MAX {
        return Err(Errno::EBUSY);
    }

    let raw = fd.as_raw_fd();
    let s = Rc::new(DnsStream {
        n_ref: Cell::new(1),
        type_,
        protocol,
        fd: RefCell::new(Some(fd)),
        peer: RefCell::new(None),
        local: RefCell::new(None),
        ifindex: Cell::new(0),
        ttl: Cell::new(0),
        identified: Cell::new(false),
        packet_received: Cell::new(false),
        requested_events: Cell::new(0),
        tfo_address: RefCell::new(tfo_address.cloned()),
        dnstls_data: DnsTlsStreamData::default(),
        dnstls_events: Cell::new(0),
        io_event_source: Cell::new(None),
        timeout_event_source: Cell::new(None),
        write_packet: Ptr::default(),
        n_written: Cell::new(0),
        write_queue: RefCell::default(),
        read_buffer: RefCell::default(),
        read_timestamp: Cell::new(0),
        on_packet: Cell::new(on_packet),
        complete: Cell::new(complete),
        transactions: List::default(),
        server: Ptr::default(),
        queries: PtrSet::default(),
        encrypted: Cell::new(false),
        stub_listener_extra: Ptr::default(),
    });

    let event = m.event_loop();
    let stream = s.clone();
    let source = event.add_io(
        raw,
        EPOLLIN,
        Rc::new(move |m: &mut Manager, _, fired| match fired {
            Fired::Io { revents, .. } => on_stream_io(m, &stream, revents),
            _ => Ok(()),
        }),
    )?;
    event.set_description(source, "dns-stream-io");
    s.io_event_source.set(Some(source));

    let stream = s.clone();
    let timeout = event
        .add_time_relative(
            CLOCK_BOOTTIME,
            connect_timeout_usec,
            0,
            Rc::new(move |m: &mut Manager, _, _| {
                dns_stream_complete(m, &stream, Some(Errno::ETIMEDOUT))
            }),
        )
        .inspect_err(|_| event.remove(source))?;
    event.set_description(timeout, "dns-stream-timeout");
    s.timeout_event_source.set(Some(timeout));

    m.dns_streams.prepend(&s);
    m.n_dns_streams[type_ as usize] += 1;
    Ok(s)
}

pub fn dns_stream_ref(s: &Rc<DnsStream>) -> Rc<DnsStream> {
    s.n_ref.set(s.n_ref.get() + 1);
    s.clone()
}

/// The last reference closes the connection.
///
/// # Panics
/// If there are more calls of this than references.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller gives its reference back and must not go on with it"
)]
pub fn dns_stream_unref(m: &mut Manager, s: Rc<DnsStream>) {
    assert!(s.n_ref.get() > 0, "the stream has no reference left");
    s.n_ref.set(s.n_ref.get() - 1);
    if s.n_ref.get() == 0 {
        dns_stream_free(m, &s);
    }
}

pub fn dns_stream_write_packet(m: &mut Manager, s: &Rc<DnsStream>, p: &Rc<DnsPacket>) -> Result {
    {
        let mut queue = s.write_queue.borrow_mut();
        // The same bytes are not queued twice, as in C.
        if !queue.contains(p) {
            queue.push_back(p.clone());
        }
    }
    dns_stream_update_io(m, s)
}

/// Takes the packet out of the queue, if it still is there.
pub fn dns_stream_unqueue_packet(s: &DnsStream, p: &DnsPacket) {
    s.write_queue.borrow_mut().retain(|q| **q != *p);
}

/// `DNS_STREAM_QUEUED()`: whether there is something to be written.
pub fn dns_stream_queued(s: &DnsStream) -> bool {
    s.fd.borrow().is_some() && s.write_packet.is_some()
}

pub fn dns_stream_detach(m: &mut Manager, s: &Rc<DnsStream>) {
    if let Some(server) = s.server.get()
        && server.stream.is(s)
    {
        dns_server_unref_stream(m, &server);
    }
}

/// Closes all connections, e.g. after the system was suspended, when they would only time out.
pub fn dns_stream_disconnect_all(m: &mut Manager) -> Result {
    log_info!("Closing all remaining TCP connections.");

    let closed = PtrSet::default();
    // Closing one may have an effect on others, so begin again after each.
    while let Some(s) = m.dns_streams.find(|s| !closed.contains(s)) {
        dns_stream_ref(&s);
        closed.insert(&s);
        let _ = dns_stream_complete(m, &s, Some(Errno::ECONNRESET));
    }

    for s in closed.to_vec() {
        dns_stream_unref(m, s);
    }
    Ok(())
}
