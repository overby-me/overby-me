//! `src/journal/journald-varlink.c`

use std::os::fd::OwnedFd;
use std::rc::Rc;

use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info};
use sd_event::{Enabled, Fired, PRIORITY_NORMAL, SourceId};
use sd_varlink::interfaces::varlink_io_systemd_journal::VL_INTERFACE_IO_SYSTEMD_JOURNAL;
use sd_varlink::interfaces::varlink_io_systemd_service::*;
use sd_varlink::json::{self, Builder, Value, VariantType};
use sd_varlink::varlink_util::{varlink_check_privileged_peer, varlink_server_new};
use sd_varlink::{LinkId, MethodFlags, Server, ServerFlags};

use crate::manager::*;
use crate::sync::{SyncReqId, sync_req_free, sync_req_new, sync_req_revalidate};

/// Each connection has at most one synchronization request.
pub type JournalServer = Server<Manager, Option<SyncReqId>>;
type Link = sd_varlink::Link<Option<SyncReqId>>;

const NOT_SUPPORTED_BY_NAMESPACES: &str = "io.systemd.Journal.NotSupportedByNamespaces";

/// The second half of Synchronize(), once everything that was enqueued before it is processed.
pub fn sync_req_varlink_reply(m: &mut Manager, id: SyncReqId) {
    let offline = m.sync_reqs.get_mut(id).is_some_and(|r| r.offline);
    if offline {
        manager_full_sync(m, true);
    }
    log_debug!(
        "Client request to sync journal ({} offlining) completed.",
        if offline { "with" } else { "without" }
    );

    let Some(req) = sync_req_free(m, id) else {
        return;
    };
    *req.link.userdata() = None;
    if let Err(e) = req.link.reply(()) {
        log_debug_errno!(e, "Failed to reply to Synchronize() client, ignoring");
    }
}

fn vl_method_synchronize(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        offline: Option<bool>,
    }
    static TABLE: &[json::DispatchField<Parameters>] = sd_varlink::dispatch_table! { Parameters;
        "offline", VariantType::Boolean, json::dispatch_tristate, offline, 0;
    };

    if link.userdata().is_some() {
        return Err(Errno::EBUSY);
    }

    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;

    let offline = match p.offline {
        // Potentially slow, so not for everybody
        Some(true) => {
            varlink_check_privileged_peer(link)?;
            true
        }
        Some(false) => false,
        // For compatibility
        None => link.peer_uid()? == 0,
    };

    let what = if offline { "with" } else { "without" };
    if offline {
        log_info!("Received client request to sync journal ({what} offlining).");
    } else {
        log_debug!("Received client request to sync journal ({what} offlining).");
    }

    let id = sync_req_new(m, link.clone())?;
    if let Some(r) = m.sync_reqs.get_mut(id) {
        r.offline = offline;
    }
    *link.userdata() = Some(id);
    sync_req_revalidate(m, id);
    Ok(())
}

fn vl_method_rotate(m: &mut Manager, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    link.dispatch_empty(parameters)?;
    varlink_check_privileged_peer(link)?;

    log_info!("Received client request to rotate journal, rotating.");
    manager_full_rotate(m);
    log_debug!("Client request to rotate journal completed.");

    link.reply(())
}

fn vl_method_flush_to_var(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    varlink_check_privileged_peer(link)?;
    if m.namespace.is_some() {
        return link.error(NOT_SUPPORTED_BY_NAMESPACES, Builder::new());
    }

    log_info!("Received client request to flush runtime journal.");
    manager_full_flush(m);
    log_debug!("Client request to flush runtime journal completed.");

    link.reply(())
}

fn vl_method_relinquish_var(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    varlink_check_privileged_peer(link)?;
    if m.namespace.is_some() {
        return link.error(NOT_SUPPORTED_BY_NAMESPACES, Builder::new());
    }

    log_info!(
        "Received client request to relinquish {} access.",
        m.system_storage.path
    );
    let _ = manager_relinquish_var(m);
    log_debug!(
        "Client request to relinquish {} access completed.",
        m.system_storage.path
    );

    link.reply(())
}

fn vl_connect(m: &mut Manager, _: &Link) -> Result {
    let _ = manager_start_or_stop_idle_timer(m);
    Ok(())
}

fn vl_disconnect(m: &mut Manager, link: &Link) {
    let id = link.userdata().take();
    if let Some(id) = id {
        sync_req_free(m, id);
    }
    let _ = manager_start_or_stop_idle_timer(m);
}

/// Has the event loop look after a connection until it is closed.
fn attach_link(m: &mut Manager, id: LinkId) -> Result {
    let Some(link) = m.varlink_server.as_ref().and_then(|s| s.link(id)) else {
        return Ok(());
    };
    let (input, output) = link.fds()?;
    // Connections that were accepted have one socket for both directions.
    if input != output {
        return Err(Errno::EINVAL);
    }

    let process = move |m: &mut Manager, source: SourceId, revents: u32| {
        if let Some(server) = m.varlink_server.clone()
            && !server.process(m, id, revents as i16)
        {
            m.event.remove(source);
        }
    };

    // For what there is to do without an event, such as a reply that was not given in the method itself
    let source = m.event.add_io(
        input,
        link.events() as u32,
        Rc::new(move |m: &mut Manager, source, fired| {
            if let Fired::Io { revents, .. } = fired {
                process(m, source, revents);
            }
            Ok(())
        }),
    )?;
    let ready = m
        .event
        .add_defer(Rc::new(move |m: &mut Manager, ready, _| {
            process(m, source, 0);
            if !m.event.exists(source) {
                m.event.remove(ready);
            }
            Ok(())
        }))?;
    for s in [source, ready] {
        m.event.set_priority(s, PRIORITY_NORMAL)?;
    }

    m.event.set_prepare(
        source,
        Some(Rc::new(move |m: &mut Manager, source, _| {
            let link = m
                .varlink_server
                .as_ref()
                .and_then(|s| s.link(id))
                .filter(|l| l.is_connected());
            match link {
                Some(link) => {
                    m.event.set_io_events(source, link.events() as u32)?;
                    if link.ready() {
                        m.event.set_enabled(ready, Enabled::OneShot)?;
                    }
                }
                // Closed by somebody else than process(), which still has to forget about it
                None => {
                    process(m, source, 0);
                    m.event.remove(source);
                    m.event.remove(ready);
                }
            }
            Ok(())
        })),
    )
}

/// `sd_varlink_server_attach_event()`
fn attach_event(m: &mut Manager) -> Result {
    let Some(server) = m.varlink_server.clone() else {
        return Ok(());
    };
    for fd in server.listen_fds() {
        let handler = Rc::new(move |m: &mut Manager, _: SourceId, fired: Fired| {
            if let (Some(server), Fired::Io { fd, .. }) = (m.varlink_server.clone(), fired)
                && let Some(id) = server.accept(m, fd)?
                && let Err(e) = attach_link(m, id)
            {
                log_debug_errno!(
                    e,
                    "Failed to add connection to event loop, disconnecting client"
                );
                if let Some(link) = server.link(id) {
                    link.close();
                }
            }
            Ok(())
        });
        let source = m.event.add_io(fd, libc::EPOLLIN as u32, handler)?;
        m.event.set_priority(source, PRIORITY_NORMAL)?;
    }
    Ok(())
}

/// Writes what is left and closes all connections, as they do in C when the event loop exits.
pub fn manager_close_varlink(m: &mut Manager) {
    let Some(server) = m.varlink_server.take() else {
        return;
    };
    server.shutdown();
    for link in server.links() {
        let _ = link.flush();
        link.close();
        server.process(m, link.id(), 0);
    }
}

pub fn manager_open_varlink(m: &mut Manager, socket: &str, fd: Option<OwnedFd>) -> Result {
    let server: JournalServer = varlink_server_new(ServerFlags::ACCOUNT_UID);
    m.varlink_server = Some(server.clone());

    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_JOURNAL,
            &VL_INTERFACE_IO_SYSTEMD_SERVICE,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Journal interface to varlink server"))?;

    server.bind_method_many(&[
        ("io.systemd.Journal.Synchronize", vl_method_synchronize),
        ("io.systemd.Journal.Rotate", vl_method_rotate),
        ("io.systemd.Journal.FlushToVar", vl_method_flush_to_var),
        ("io.systemd.Journal.RelinquishVar", vl_method_relinquish_var),
        ("io.systemd.service.Ping", varlink_method_ping),
        (
            "io.systemd.service.SetLogLevel",
            varlink_method_set_log_level,
        ),
        (
            "io.systemd.service.GetLogLevel",
            varlink_method_get_log_level,
        ),
        (
            "io.systemd.service.GetEnvironment",
            varlink_method_get_environment,
        ),
    ])?;
    server.bind_connect(vl_connect);
    server.bind_disconnect(vl_disconnect);

    match fd {
        None => server.listen_address(socket, 0o666)?,
        Some(fd) => server.listen_fd(fd)?,
    }
    attach_event(m)
}
