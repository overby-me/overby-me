//! Sockets for UDP that we lost interest in are kept open for a few seconds, so that the kernel does not send an ICMP error to a server
//! whose reply comes late, see <https://github.com/systemd/systemd/issues/17421>.

use crate::prelude::*;

const SOCKET_GRAVEYARD_USEC: Usec = 5 * USEC_PER_SEC;
const SOCKET_GRAVEYARD_MAX: usize = 100;

pub struct SocketGraveyard {
    pub deadline: Usec,
    /// It has the descriptor.
    pub io_event_source: Cell<Option<SourceId>>,
}

fn socket_graveyard_free(m: &mut Manager, g: &Rc<SocketGraveyard>) {
    m.socket_graveyard.remove(g);
    if let Some(source) = g.io_event_source.take() {
        if let Some(fd) = m.event_loop().io_fd(source) {
            log_debug!("Closing graveyard socket fd {fd}");
        }
        m.event_loop().remove(source);
    }
}

/// Closes those whose time is over. There is no timer, this is called before a new socket is opened.
pub fn manager_socket_graveyard_process(m: &mut Manager) {
    while let Some(g) = m.socket_graveyard.last() {
        if g.deadline > m.now(CLOCK_BOOTTIME) {
            break;
        }
        socket_graveyard_free(m, &g);
    }
}

pub fn manager_socket_graveyard_clear(m: &mut Manager) {
    while let Some(g) = m.socket_graveyard.first() {
        socket_graveyard_free(m, &g);
    }
}

fn manager_socket_graveyard_make_room(m: &mut Manager) {
    while m.socket_graveyard.len() >= SOCKET_GRAVEYARD_MAX
        && let Some(g) = m.socket_graveyard.last()
    {
        socket_graveyard_free(m, &g);
    }
}

pub fn manager_add_socket_to_graveyard(m: &mut Manager, fd: OwnedFd) -> Result {
    manager_socket_graveyard_process(m);
    manager_socket_graveyard_make_room(m);

    let g = Rc::new(SocketGraveyard {
        deadline: m.now(CLOCK_BOOTTIME) + SOCKET_GRAVEYARD_USEC,
        io_event_source: Cell::new(None),
    });

    // Whatever happened, there is nothing to be read. That the socket is closed is enough.
    let raw = fd.as_raw_fd();
    let handled = g.clone();
    let source = m
        .event_loop()
        .add_io_owned(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(move |m: &mut Manager, _, _| {
                socket_graveyard_free(m, &handled);
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to create graveyard IO source"))?;
    m.event_loop().set_description(source, "graveyard");
    g.io_event_source.set(Some(source));
    m.socket_graveyard.prepend(&g);

    log_debug!("Added socket {raw} to graveyard");
    Ok(())
}

#[cfg(test)]
#[path = "tests/socket_graveyard.rs"]
mod tests;
