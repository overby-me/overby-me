//! DNS-over-TLS. The connection reads from the socket itself. What it wants to write goes to a buffer in memory, and from there
//! through [`dns_stream_writev`], which can do TCP fast open.

use std::io::IoSlice;

use crate::dns_server::dns_server_get_dns_over_tls_mode;
use crate::dns_stream::{
    DNS_STREAM_WRITE_TLS_DATA, dns_stream_ref, dns_stream_unref, dns_stream_writev,
};
use crate::prelude::*;
use crate::ssl_util::{
    SSL_ERROR_SYSCALL, SSL_ERROR_WANT_READ, SSL_ERROR_WANT_WRITE, SSL_ERROR_ZERO_RETURN, Ssl,
    SslCtx, SslSession,
};

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLOUT: u32 = libc::EPOLLOUT as u32;

#[derive(Default)]
pub struct DnsTlsManagerData {
    ctx: Option<SslCtx>,
}

/// Remembers the last session, to be resumed by the next connection.
#[derive(Default)]
pub struct DnsTlsServerData {
    session: Ptr<SslSession>,
}

impl DnsTlsServerData {
    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }
}

#[derive(Default)]
pub struct DnsTlsStreamData {
    /// What the last attempt returned, positive once it is done.
    handshake: Cell<i32>,
    /// We said goodbye and wait for the other side to do so. This has a reference to the stream.
    shutdown: Cell<bool>,
    ssl: RefCell<Option<Ssl>>,
    /// How much of the buffer is written already.
    buffer_offset: Cell<usize>,
}

impl DnsTlsStreamData {
    /// Only for one function of the library at a time.
    #[expect(
        clippy::expect_used,
        reason = "C asserts this as well: a stream that is encrypted has it until it is freed"
    )]
    fn ssl<T>(&self, f: impl FnOnce(&mut Ssl) -> T) -> T {
        f(self
            .ssl
            .borrow_mut()
            .as_mut()
            .expect("the stream is not encrypted"))
    }

    fn get_error(&self, r: i32) -> i32 {
        self.ssl(|s| s.get_error(r))
    }

    fn error_string(&self, error: i32) -> String {
        self.ssl(|s| s.error_string(error))
    }
}

/// The events to wait for, `None` if it is another error.
fn wanted_events(error: i32) -> Option<u32> {
    match error {
        SSL_ERROR_WANT_READ => Some(EPOLLIN),
        SSL_ERROR_WANT_WRITE => Some(EPOLLOUT),
        _ => None,
    }
}

fn add_events(stream: &DnsStream, events: u32) {
    stream
        .dnstls_events
        .set(stream.dnstls_events.get() | events);
}

/// `EAGAIN` if there is something left.
fn dnstls_flush_write_buffer(stream: &DnsStream) -> Result {
    let data = &stream.dnstls_data;
    let offset = data.buffer_offset.get();
    let (r, length) = {
        let ssl = data.ssl.borrow();
        let buffer = ssl.as_ref().map_or(&[][..], Ssl::written);
        if offset >= buffer.len() {
            return Ok(());
        }
        let iov = [IoSlice::new(&buffer[offset..])];
        (
            dns_stream_writev(stream, &iov, DNS_STREAM_WRITE_TLS_DATA),
            buffer.len(),
        )
    };
    match r {
        Ok(n) if offset + n < length => {
            data.buffer_offset.set(offset + n);
            add_events(stream, EPOLLOUT);
            Err(Errno::EAGAIN)
        }
        Ok(_) => {
            data.ssl(Ssl::reset_written);
            data.buffer_offset.set(0);
            Ok(())
        }
        Err(e) => {
            if e == Errno::EAGAIN {
                add_events(stream, EPOLLOUT);
            }
            Err(e)
        }
    }
}

/// `EOPNOTSUPP` if there is no OpenSSL.
pub fn dnstls_stream_connect_tls(
    m: &mut Manager,
    stream: &Rc<DnsStream>,
    server: &Rc<DnsServer>,
) -> Result {
    dnstls_manager_init(m)?;
    let ctx = m.dnstls_data.ctx.as_ref().ok_or(Errno::EOPNOTSUPP)?;
    let fd = stream
        .fd
        .borrow()
        .as_ref()
        .map(|fd| fd.as_raw_fd())
        .ok_or(Errno::EBADF)?;

    let data = &stream.dnstls_data;
    data.buffer_offset.set(0);
    let mut s = Ssl::new_client(ctx, fd, server.dnstls_data.session.get().as_ref())?;

    if dns_server_get_dns_over_tls_mode(m, server) == DnsOverTlsMode::Yes {
        s.verify_peer(server.server_name.as_deref(), server.address)?;
    }

    if let Some(name) = &server.server_name
        && let Err(e) = s.set_host_name(name)
    {
        log_debug!(
            "Failed to set server name: {}",
            s.error_string(crate::ssl_util::SSL_ERROR_SSL)
        );
        return Err(e);
    }

    let handshake = s.do_handshake();
    data.handshake.set(handshake);
    if handshake <= 0 {
        let error = s.get_error(handshake);
        if wanted_events(error).is_none() {
            log_debug!(
                "Failed to invoke SSL_do_handshake: {}",
                s.error_string(error)
            );
            return Err(Errno::ECONNREFUSED);
        }
    }

    stream.encrypted.set(true);
    data.ssl.replace(Some(s));

    match dnstls_flush_write_buffer(stream) {
        Err(e) if e != Errno::EAGAIN => {
            data.ssl.take();
            Err(e)
        }
        _ => Ok(()),
    }
}

pub fn dnstls_stream_free(stream: &DnsStream) {
    stream.dnstls_data.ssl.take();
}

/// What is the same for the two places that shut down: logs why it did not work, if that is not just a matter of time.
fn log_shutdown_error(data: &DnsTlsStreamData, error: i32) {
    if error == SSL_ERROR_SYSCALL {
        let e = Errno::last();
        if e as i32 > 0 {
            log_debug_errno!(e, "Failed to invoke SSL_shutdown, ignoring");
        }
    } else {
        log_debug!(
            "Failed to invoke SSL_shutdown, ignoring: {}",
            data.error_string(error)
        );
    }
}

/// Whether the connection is closed, `DNSTLS_STREAM_CLOSED`. `EAGAIN` if there is no more to be done until the next event.
pub fn dnstls_stream_on_io(m: &mut Manager, stream: &Rc<DnsStream>, revents: u32) -> Result<bool> {
    let data = &stream.dnstls_data;

    if revents & EPOLLOUT != 0 && stream.dnstls_events.get() & EPOLLOUT != 0 {
        dnstls_flush_write_buffer(stream)?;
    }

    if data.shutdown.get() {
        let r = data.ssl(Ssl::shutdown);
        if r == 0 {
            stream.dnstls_events.set(0);
            dnstls_flush_write_buffer(stream)?;
            return Err(Errno::EAGAIN);
        } else if r < 0 {
            let error = data.get_error(r);
            if let Some(events) = wanted_events(error) {
                stream.dnstls_events.set(events);
                dnstls_flush_write_buffer(stream)?;
                return Err(Errno::EAGAIN);
            }
            log_shutdown_error(data, error);
        }

        stream.dnstls_events.set(0);
        data.shutdown.set(false);
        dnstls_flush_write_buffer(stream)?;

        dns_stream_unref(m, stream.clone());
        return Ok(true);
    }

    if data.handshake.get() <= 0 {
        let handshake = data.ssl(Ssl::do_handshake);
        data.handshake.set(handshake);
        if handshake <= 0 {
            let error = data.get_error(handshake);
            let Some(events) = wanted_events(error) else {
                log_debug!(
                    "Failed to invoke SSL_do_handshake: {}",
                    data.error_string(error)
                );
                return Err(Errno::ECONNREFUSED);
            };
            stream.dnstls_events.set(events);
            dnstls_flush_write_buffer(stream)?;
            return Err(Errno::EAGAIN);
        }

        stream.dnstls_events.set(0);
        dnstls_flush_write_buffer(stream)?;
    }

    Ok(false)
}

fn shutdown_later(stream: &Rc<DnsStream>) {
    if !stream.dnstls_data.shutdown.replace(true) {
        dns_stream_ref(stream);
    }
}

/// `EAGAIN` if the other side still has to answer, in which case the stream must not be stopped yet.
pub fn dnstls_stream_shutdown(stream: &Rc<DnsStream>, error: Option<Errno>) -> Result {
    let data = &stream.dnstls_data;

    if let Some(server) = stream.server.get()
        && let Some(session) = data.ssl(|s| s.session())
    {
        server.dnstls_data.session.set(Some(session));
    }

    if error == Some(Errno::ETIMEDOUT) {
        let r = data.ssl(Ssl::shutdown);
        if r == 0 {
            shutdown_later(stream);

            stream.dnstls_events.set(0);
            dnstls_flush_write_buffer(stream)?;
            return Err(Errno::EAGAIN);
        } else if r < 0 {
            let ssl_error = data.get_error(r);
            if let Some(events) = wanted_events(ssl_error) {
                stream.dnstls_events.set(events);
                match dnstls_flush_write_buffer(stream) {
                    Err(e) if e != Errno::EAGAIN => return Err(e),
                    _ => (),
                }
                shutdown_later(stream);
                return Err(Errno::EAGAIN);
            }
            log_shutdown_error(data, ssl_error);
        }

        stream.dnstls_events.set(0);
        dnstls_flush_write_buffer(stream)?;
    }

    Ok(())
}

pub fn dnstls_stream_writev(stream: &DnsStream, iov: &[IoSlice<'_>]) -> Result<usize> {
    if iov.iter().all(|i| i.is_empty()) {
        return Err(Errno::EINVAL);
    }
    let data = &stream.dnstls_data;

    // OpenSSL cannot collect several writes for one record.
    let buf: Vec<u8> = iov.iter().flat_map(|i| i.iter().copied()).collect();
    let r = data.ssl(|s| s.write(&buf));
    let r = if r <= 0 {
        let error = data.get_error(r);
        if let Some(events) = wanted_events(error) {
            stream.dnstls_events.set(events);
            Err(Errno::EAGAIN)
        } else if error == SSL_ERROR_ZERO_RETURN {
            stream.dnstls_events.set(0);
            Ok(0)
        } else {
            log_debug!("Failed to invoke SSL_write: {}", data.error_string(error));
            stream.dnstls_events.set(0);
            Err(Errno::EPIPE)
        }
    } else {
        stream.dnstls_events.set(0);
        Ok(r as usize)
    };

    dnstls_flush_write_buffer(stream)?;
    r
}

pub fn dnstls_stream_read(stream: &DnsStream, buf: &mut [u8]) -> Result<usize> {
    let data = &stream.dnstls_data;

    let r = data.ssl(|s| s.read(buf));
    let r = if r <= 0 {
        let error = data.get_error(r);
        if let Some(events) = wanted_events(error) {
            // SSL_ERROR_WANT_READ can mean that OpenSSL has to negotiate again, or that there is no data. One cannot tell the
            // difference, so never wait for EPOLLIN here: if it is the former, the next write says so again.
            stream.dnstls_events.set(events & EPOLLOUT);
            Err(Errno::EAGAIN)
        } else if error == SSL_ERROR_ZERO_RETURN {
            stream.dnstls_events.set(0);
            Ok(0)
        } else {
            log_debug!("Failed to invoke SSL_read: {}", data.error_string(error));
            stream.dnstls_events.set(0);
            Err(Errno::EPIPE)
        }
    } else {
        stream.dnstls_events.set(0);
        Ok(r as usize)
    };

    // There is something in it if there was another negotiation.
    dnstls_flush_write_buffer(stream)?;
    r
}

pub fn dnstls_server_free(server: &DnsServer) {
    server.dnstls_data.session.take();
}

/// Loads the libraries when they are needed for the first time, `EOPNOTSUPP` if there are none.
pub fn dnstls_manager_init(manager: &mut Manager) -> Result {
    if manager.dnstls_data.ctx.is_none() {
        manager.dnstls_data.ctx = Some(SslCtx::new_client(LOG_WARNING)?);
    }
    Ok(())
}

pub fn dnstls_manager_free(manager: &mut Manager) {
    manager.dnstls_data.ctx = None;
}
