//! What sd-varlink does with the help of an event loop, for the servers and connections of the
//! manager: `sd_varlink_server_attach_event()` and `sd_varlink_attach_event()`.

use std::os::fd::RawFd;
use std::rc::Rc;

use sd_basic::{Result, log_debug_errno};
use sd_event::{Enabled, Fired, SourceId};
use sd_varlink::{Link, LinkId, Server, Step, Varlink};

use crate::manager::Manager;

/// The event sources of a connection to a client.
#[derive(Default)]
pub struct LinkEventSources {
    io: Option<SourceId>,
    /// For what there is to do without an event on the socket.
    defer: Option<SourceId>,
}

pub type VarlinkServer = Server<Manager, LinkEventSources>;

/// A connection to a client. Clones are handles to the same connection.
pub type VarlinkLink = Link<LinkEventSources>;

/// Called after a client is gone, to forget about it.
pub type DisconnectHandler = fn(&mut Manager, &VarlinkLink);

/// A server whose sockets and connections are watched by the event loop.
pub struct AttachedServer {
    pub server: VarlinkServer,
    priority: i64,
    sockets: Vec<(RawFd, SourceId)>,
}

impl AttachedServer {
    pub fn new(
        server: VarlinkServer,
        priority: i64,
        disconnect: Option<DisconnectHandler>,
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
    pub fn watch_sockets(&mut self, event: &mut sd_event::EventLoop<Manager>) -> Result {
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

    /// `sd_varlink_server_unref()`, which also closes the connections.
    pub fn free(self, m: &mut Manager) {
        for (_, source) in self.sockets {
            m.event.remove(source);
        }
        for link in self.server.links() {
            varlink_detach_event(m, &link);
            link.close();
        }
        self.server.shutdown();
    }
}

fn connect_callback(m: &mut Manager, server: &VarlinkServer, fd: RawFd, priority: i64) -> Result {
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

fn varlink_attach_event(
    m: &mut Manager,
    server: &VarlinkServer,
    link: &VarlinkLink,
    priority: i64,
) -> Result {
    // Connections that were accepted have one descriptor for both directions.
    let (fd, _) = link.fds()?;
    let id = link.id();

    let s = server.clone();
    let io = m.event.add_io(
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
    m.event.set_prepare(
        io,
        Some(Rc::new(move |m, _, _| prepare_callback(m, &s, id))),
    )?;
    m.event.set_priority(io, priority)?;
    m.event.set_description(io, "json-stream-input");

    let s = server.clone();
    let defer = m.event.add_defer(Rc::new(move |m, _, _| {
        s.process(m, id, 0);
        Ok(())
    }))?;
    link.userdata().defer = Some(defer);
    m.event.set_enabled(defer, Enabled::Off)?;
    m.event.set_priority(defer, priority)?;
    m.event.set_description(defer, "varlink-defer");
    Ok(())
}

fn prepare_callback(m: &mut Manager, server: &VarlinkServer, id: LinkId) -> Result {
    let Some(link) = server.link(id) else {
        // Closed behind the back of the server, which finds out now.
        server.process(m, id, 0);
        return Ok(());
    };
    let (io, defer) = {
        let sources = link.userdata();
        (sources.io, sources.defer)
    };
    if let Some(io) = io {
        m.event.set_io_events(io, link.events() as u32)?;
    }
    if let Some(defer) = defer
        && link.ready()
    {
        m.event.set_enabled(defer, Enabled::OneShot)?;
    }
    Ok(())
}

/// To be called before the descriptor can be used for something else, which the event loop would
/// stop to watch instead.
fn varlink_detach_event(m: &mut Manager, link: &VarlinkLink) {
    let LinkEventSources { mut io, mut defer } = std::mem::take(&mut *link.userdata());
    m.event.drop_source(&mut io);
    m.event.drop_source(&mut defer);
}

/// The client side of a connection, for calls without a reply. There is no timeout to look after,
/// since nothing is ever waited for.
pub struct AttachedClient {
    pub varlink: Varlink,
    io: SourceId,
}

impl AttachedClient {
    /// `get` is where the manager keeps the client. `disconnected` is called after it was taken out
    /// of there because the connection is gone, with the reason.
    pub fn attach(
        m: &mut Manager,
        varlink: Varlink,
        priority: i64,
        get: fn(&mut Manager) -> &mut Option<AttachedClient>,
        disconnected: fn(&mut Manager, &str),
    ) -> Result {
        let handler = Rc::new(move |m: &mut Manager, _, fired| {
            if let (Fired::Io { revents, .. }, Some(client)) = (fired, get(m)) {
                client.varlink.handle_revents(revents as i16);
            }
            client_process(m, get, disconnected);
            Ok(())
        });
        let io = m.event.add_io(varlink.fd()?, 0, handler)?;
        let prepare = Rc::new(move |m: &mut Manager, source, _| {
            let Some(client) = get(m) else { return Ok(()) };
            if client.varlink.ready() {
                client_process(m, get, disconnected);
                return Ok(());
            }
            let events = client.varlink.events()?;
            m.event.set_io_events(source, events as u32)
        });
        let r = m
            .event
            .set_prepare(io, Some(prepare))
            .and_then(|()| m.event.set_priority(io, priority));
        if let Err(e) = r {
            m.event.remove(io);
            return Err(e);
        }
        *get(m) = Some(AttachedClient { varlink, io });
        Ok(())
    }

    pub fn free(self, m: &mut Manager) {
        m.event.remove(self.io);
    }
}

fn client_process(
    m: &mut Manager,
    get: fn(&mut Manager) -> &mut Option<AttachedClient>,
    disconnected: fn(&mut Manager, &str),
) {
    while let Some(client) = get(m) {
        let reason = match client.varlink.process() {
            Ok(Step::Idle) => return,
            Ok(Step::Reply(reply)) => reply.error_id,
            Ok(Step::Progress) => None,
            Err(_) => None,
        };
        if client.varlink.is_connected() {
            continue;
        }
        if let Some(client) = get(m).take() {
            client.free(m);
        }
        disconnected(
            m,
            reason.as_deref().unwrap_or(sd_varlink::ERROR_DISCONNECTED),
        );
        return;
    }
}
