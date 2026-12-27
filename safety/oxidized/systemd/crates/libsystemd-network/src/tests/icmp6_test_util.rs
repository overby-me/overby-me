//! Stands in for ICMPv6 sockets, as upstream's icmp6-test-util.c, on the thread that called [`enable`].

use std::cell::{Cell, RefCell};
use std::net::Ipv6Addr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use sd_basic::Result;
use sd_basic::socket_util::{next_datagram_size_fd, socketpair};
use sd_basic::time::{TripleTimestamp, USEC_INFINITY, USEC_PER_SEC};
use sd_event::{EventLoop, Handler, HasEventLoop};

pub const DUMMY_LINK_LOCAL: Ipv6Addr =
    Ipv6Addr::new(0xfe80, 0, 0, 0, 0x1234, 0x56ff, 0xfe78, 0x9abc);

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    /// The socket for the next router, or the other end of that of the host that was opened last.
    static TEST_FD: RefCell<Option<OwnedFd>> = const { RefCell::new(None) };
    pub static TEST_IFINDEX: Cell<i32> = const { Cell::new(42) };
}

pub fn enable() {
    ENABLED.set(true);
}

pub fn pair(socket_type: i32) -> (OwnedFd, OwnedFd) {
    socketpair(
        libc::AF_UNIX,
        socket_type | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .unwrap()
}

pub fn set_router_fd(fd: OwnedFd) {
    TEST_FD.set(Some(fd));
}

/// The router's end of the socket of a host.
pub fn take_router_fd() -> OwnedFd {
    TEST_FD.take().unwrap()
}

pub fn icmp6_bind(ifindex: i32, is_router: bool) -> Option<Result<OwnedFd>> {
    if !ENABLED.get() {
        return None;
    }
    TEST_IFINDEX.set(ifindex);
    if is_router {
        return Some(Ok(take_router_fd()));
    }
    let (ours, theirs) = pair(libc::SOCK_DGRAM);
    TEST_FD.set(Some(theirs));
    Some(Ok(ours))
}

pub fn icmp6_send(fd: BorrowedFd<'_>, packet: &[u8]) -> Option<Result> {
    ENABLED
        .get()
        .then(|| nix::unistd::write(fd, packet).map(drop))
}

pub fn icmp6_receive(
    fd: BorrowedFd<'_>,
    buffer: &mut [u8],
) -> Option<Result<(Ipv6Addr, i32, TripleTimestamp)>> {
    if !ENABLED.get() {
        return None;
    }
    let size = buffer.len();
    assert_eq!(nix::unistd::read(fd, buffer), Ok(size));
    Some(Ok((
        DUMMY_LINK_LOCAL,
        TEST_IFINDEX.get(),
        TripleTimestamp::now(),
    )))
}

/// What the handlers of the tests work on.
pub struct State {
    pub event: EventLoop<State>,
    /// Ends [`State::run_loop`].
    pub exit: bool,
    pub count: usize,
    /// The router's end of the socket.
    pub router_fd: Option<OwnedFd>,
}

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl State {
    pub fn new() -> Self {
        enable();
        let mut state = Self {
            event: EventLoop::new().unwrap(),
            exit: false,
            count: 0,
            router_fd: None,
        };
        let timeout: Handler<Self> = Rc::new(|_, _, _| panic!("timed out"));
        state
            .event
            .add_time_relative(libc::CLOCK_BOOTTIME, 30 * USEC_PER_SEC, 0, timeout)
            .unwrap();
        state
    }

    /// Dispatches one event.
    pub fn run(&mut self) {
        while !sd_event::run(self, USEC_INFINITY).unwrap() {}
    }

    pub fn run_loop(&mut self) {
        while !self.exit {
            self.run();
        }
    }

    pub fn write(&self, data: &[u8]) {
        assert_eq!(
            nix::unistd::write(self.router_fd.as_ref().unwrap(), data),
            Ok(data.len())
        );
    }

    pub fn read(&self) -> Result<Vec<u8>> {
        let fd = self.router_fd.as_ref().unwrap();
        let mut buf = vec![0; next_datagram_size_fd(fd.as_fd())?];
        assert_eq!(nix::unistd::read(fd, &mut buf), Ok(buf.len()));
        Ok(buf)
    }

    /// Takes the router's end of the socket that was opened last, and calls `handler` when something can be read from it.
    pub fn watch(&mut self, handler: impl Fn(&mut Self) + 'static) {
        let fd = take_router_fd();
        let handler: Handler<Self> = Rc::new(move |m, _, _| {
            handler(m);
            Ok(())
        });
        self.event
            .add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
            .unwrap();
        self.router_fd = Some(fd);
    }
}
