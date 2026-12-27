//! What sd-varlink does with the help of an event loop: `sd_varlink_server_attach_event()` and
//! `sd_varlink_attach_event()`.

use std::cell::{Cell, RefCell, RefMut};
use std::os::fd::RawFd;
use std::rc::Rc;

use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_event::{Enabled, Fired, Handler, SourceId};
use sd_varlink::{Link, LinkId, Reply, Server, ServerFlags, Step, Varlink};

use crate::bus_event::HasBus;
use crate::event_source::add_signal;

/// What is kept about a client: its event sources, and what the daemon adds.
#[derive(Default)]
pub struct LinkState<U> {
    io: Option<SourceId>,
    /// For what there is to do without an event on the socket.
    defer: Option<SourceId>,
    pub data: U,
}

pub type VarlinkServer<M> = Server<M, LinkState<<M as HasBus>::LinkData>>;

/// A connection to a client. Clones are handles to the same connection.
pub type VarlinkLink<M> = Link<LinkState<<M as HasBus>::LinkData>>;

/// Called after a client is gone, to forget about it.
pub type DisconnectHandler<M> = fn(&mut M, &VarlinkLink<M>);

/// A server whose sockets and connections are watched by the event loop.
pub struct AttachedServer<M: HasBus> {
    pub server: VarlinkServer<M>,
    priority: i64,
    sockets: Vec<(RawFd, SourceId)>,
}

impl<M: HasBus> AttachedServer<M> {
    pub fn new(
        server: VarlinkServer<M>,
        priority: i64,
        disconnect: Option<DisconnectHandler<M>>,
    ) -> Self {
        server.bind_disconnect(move |m, link| {
            varlink_detach_event(m, link);
            if let Some(f) = disconnect {
                f(m, link);
            }
        });
        Self {
            server,
            priority,
            sockets: Vec::new(),
        }
    }

    /// Watches the sockets that were added to the server since the last time.
    pub fn watch_sockets(&mut self, event: &mut sd_event::EventLoop<M>) -> Result {
        for fd in self.server.listen_fds() {
            if self.sockets.iter().any(|(other, _)| *other == fd) {
                continue;
            }
            let (server, priority) = (self.server.clone(), self.priority);
            let source = event.add_io(
                fd,
                libc::EPOLLIN as u32,
                Rc::new(move |m, _, _| connect_callback(m, &server, fd, priority)),
            )?;
            self.sockets.push((fd, source));
            event.set_priority(source, priority)?;
            event.set_description(source, "varlink-server-event-source");
        }
        Ok(())
    }

    /// Watches connections that did not come from one of the sockets, e.g. what `listen_auto()` found.
    pub fn attach_connections(&self, m: &mut M) -> Result {
        for link in self.server.links() {
            if link.userdata().io.is_none() {
                varlink_attach_event(m, &self.server, &link, self.priority)?;
            }
        }
        Ok(())
    }

    /// `sd_varlink_server_unref()`, which also closes the connections.
    pub fn free(self, m: &mut M) {
        for (_, source) in self.sockets {
            m.event_loop().remove(source);
        }
        for link in self.server.links() {
            varlink_detach_event(m, &link);
            link.close();
        }
        self.server.shutdown();
    }
}

fn connect_callback<M: HasBus>(
    m: &mut M,
    server: &VarlinkServer<M>,
    fd: RawFd,
    priority: i64,
) -> Result {
    if let Some(id) = server.accept(m, fd)?
        && let Some(link) = server.link(id)
        && let Err(e) = varlink_attach_event(m, server, &link, priority)
    {
        log_debug_errno!(e, "{}: Failed to attach new connection", link.description());
        varlink_detach_event(m, &link);
        link.close();
    }
    Ok(())
}

fn varlink_attach_event<M: HasBus>(
    m: &mut M,
    server: &VarlinkServer<M>,
    link: &VarlinkLink<M>,
    priority: i64,
) -> Result {
    // Connections that were accepted have one descriptor for both directions.
    let (fd, _) = link.fds()?;
    let id = link.id();
    let event = m.event_loop();

    let s = server.clone();
    let io = event.add_io(
        fd,
        0,
        Rc::new(move |m, _, fired| {
            if let Fired::Io { revents, .. } = fired {
                s.process(m, id, revents as i16);
            }
            Ok(())
        }),
    )?;
    link.userdata().io = Some(io);
    let s = server.clone();
    event.set_prepare(
        io,
        Some(Rc::new(move |m, _, _| prepare_callback(m, &s, id))),
    )?;
    event.set_priority(io, priority)?;
    event.set_description(io, "json-stream-input");

    let s = server.clone();
    let defer = event.add_defer(Rc::new(move |m, _, _| {
        s.process(m, id, 0);
        Ok(())
    }))?;
    link.userdata().defer = Some(defer);
    event.set_enabled(defer, Enabled::Off)?;
    event.set_priority(defer, priority)?;
    event.set_description(defer, "varlink-defer");
    Ok(())
}

fn prepare_callback<M: HasBus>(m: &mut M, server: &VarlinkServer<M>, id: LinkId) -> Result {
    let Some(link) = server.link(id) else {
        // Closed behind the back of the server, which finds out now.
        server.process(m, id, 0);
        return Ok(());
    };
    let (io, defer) = {
        let state = link.userdata();
        (state.io, state.defer)
    };
    if let Some(io) = io {
        m.event_loop().set_io_events(io, link.events() as u32)?;
    }
    if let Some(defer) = defer
        && link.ready()
    {
        m.event_loop().set_enabled(defer, Enabled::OneShot)?;
    }
    Ok(())
}

/// To be called before the descriptor can be used for something else, which the event loop would stop to watch instead.
fn varlink_detach_event<M: HasBus>(m: &mut M, link: &VarlinkLink<M>) {
    let (mut io, mut defer) = {
        let mut state = link.userdata();
        (state.io.take(), state.defer.take())
    };
    m.event_loop().drop_source(&mut io);
    m.event_loop().drop_source(&mut defer);
}

struct ClientData {
    varlink: RefCell<Varlink>,
    /// For the socket and for timeouts, as long as the event loop looks after the connection.
    sources: Cell<Option<(SourceId, SourceId)>>,
}

/// The client side of a connection, `sd_varlink_attach_event()`. Clones are the same one. It lives until it is closed, by
/// either side.
#[derive(Clone)]
pub struct AttachedClient(Rc<ClientData>);

/// Gets every reply. After one that has [`ReplyFlags::LOCAL`](sd_varlink::ReplyFlags::LOCAL) set there is none anymore.
pub type ClientReplyHandler<M> = Rc<dyn Fn(&mut M, &AttachedClient, Reply)>;

impl AttachedClient {
    pub fn attach<M: HasBus>(
        m: &mut M,
        varlink: Varlink,
        priority: i64,
        reply: ClientReplyHandler<M>,
    ) -> Result<Self> {
        let fd = varlink.fd()?;
        let client = Self(Rc::new(ClientData {
            varlink: RefCell::new(varlink),
            sources: Cell::new(None),
        }));
        let (c, r) = (client.clone(), reply.clone());
        let handler: Handler<M> = Rc::new(move |m, _, fired| {
            if let Fired::Io { revents, .. } = fired {
                c.varlink().handle_revents(revents as i16);
            }
            c.process(m, &r);
            Ok(())
        });

        let event = m.event_loop();
        let io = event.add_io(fd, 0, handler.clone())?;
        let time = match event.add_time(libc::CLOCK_MONOTONIC, USEC_INFINITY, 0, handler) {
            Ok(time) => time,
            Err(e) => {
                event.remove(io);
                return Err(e);
            }
        };
        client.0.sources.set(Some((io, time)));
        let c = client.clone();
        event.set_prepare(io, Some(Rc::new(move |m, _, _| c.prepare(m, &reply))))?;
        event.set_priority(io, priority)?;
        event.set_priority(time, priority)?;
        Ok(client)
    }

    /// Do not hold on to it across calls to the event loop.
    pub fn varlink(&self) -> RefMut<'_, Varlink> {
        self.0.varlink.borrow_mut()
    }

    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// No more replies are passed on, not even those that arrived already.
    pub fn close<M: HasBus>(&self, m: &mut M) {
        self.detach(m);
        self.varlink().close();
    }

    fn detach<M: HasBus>(&self, m: &mut M) {
        if let Some((io, time)) = self.0.sources.take() {
            m.event_loop().remove(io);
            m.event_loop().remove(time);
        }
    }

    fn prepare<M: HasBus>(&self, m: &mut M, reply: &ClientReplyHandler<M>) -> Result {
        if self.varlink().ready() {
            self.process(m, reply);
        }
        let Some((io, time)) = self.0.sources.get() else {
            return Ok(());
        };
        let events = self.varlink().events()?;
        let until = self.varlink().timeout()?;
        let event = m.event_loop();
        event.set_io_events(io, events as u32)?;
        if until == USEC_INFINITY {
            return event.set_enabled(time, Enabled::Off);
        }
        event.set_time(time, until)?;
        event.set_enabled(time, Enabled::OneShot)
    }

    fn process<M: HasBus>(&self, m: &mut M, reply: &ClientReplyHandler<M>) {
        while self.0.sources.get().is_some() {
            let step = self.varlink().process();
            match step {
                Ok(Step::Idle) => return,
                Ok(Step::Reply(r)) => reply(m, self, r),
                Ok(Step::Progress) => (),
                // Another error is followed by a reply that says so.
                Err(Errno::ENOTCONN) => self.detach(m),
                Err(_) => (),
            }
        }
    }
}

/// `sd_varlink_server_loop_auto()` for a server whose methods need the event loop, e.g. to ask polkit: serves whoever
/// started us, until the last connection is closed.
pub fn varlink_server_loop_auto<M: crate::Application>(
    m: &mut M,
    server: VarlinkServer<M>,
) -> Result {
    varlink_server_loop_auto_full(m, server, None)
}

/// The same for a server that has something to clean up when a client is gone.
pub fn varlink_server_loop_auto_full<M: crate::Application>(
    m: &mut M,
    server: VarlinkServer<M>,
    disconnect: Option<DisconnectHandler<M>>,
) -> Result {
    for (flag, signo) in [
        (ServerFlags::HANDLE_SIGINT, libc::SIGINT),
        (ServerFlags::HANDLE_SIGTERM, libc::SIGTERM),
    ] {
        if server.flags().contains(flag) {
            let exit = Rc::new(|m: &mut M, _: &_| m.daemon().exit(0));
            add_signal(m.event_loop(), signo, exit)?;
        }
    }
    let mut attached = AttachedServer::new(server, 0, disconnect);
    attached.server.listen_auto()?;
    attached.watch_sockets(m.event_loop())?;
    attached.attach_connections(m)?;

    let mut had_clients = false;
    while m.daemon().exit_code().is_none() {
        let clients = !attached.server.links().is_empty();
        if had_clients && !clients {
            break;
        }
        had_clients |= clients;
        crate::daemon::run(m, sd_basic::time::USEC_INFINITY)?;
    }
    attached.free(m);
    Ok(())
}
