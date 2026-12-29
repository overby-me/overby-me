//! Has a SOCKS proxy connect us to the server: version 4, 4a, and 5 (RFC 1928 and 1929). The messages are curl's. Unlike curl we do not
//! offer to authenticate with GSSAPI.

use std::net::{IpAddr, SocketAddr};

use sd_basic::time::Usec;

use crate::http_client::{Url, poll, resolve, since_ms};
use crate::http_proxy::{Proxy, ProxyKind};
use crate::http_transport::{Progress, Transport, TransportError};

/// A conversation with the proxy, in which each side waits for the other.
struct Dialog<'a> {
    transport: &'a mut Transport,
    input: Vec<u8>,
    start: Usec,
    deadline: Usec,
}

impl Dialog<'_> {
    async fn wait(&self, events: i32) -> Result<(), String> {
        let events = self.transport.events(events as u32) as i16;
        if poll(self.transport, events, self.deadline).await {
            return Ok(());
        }
        Err(format!(
            "Connection timed out after {} milliseconds",
            since_ms(self.start)
        ))
    }

    async fn send(&mut self, data: &[u8]) -> Result<(), String> {
        let mut data = data.to_vec();
        loop {
            let r = self.transport.write(&mut data);
            match r.map_err(|e| format!("Failed to send SOCKS request: {e}"))? {
                Progress::Blocked => self.wait(libc::EPOLLOUT).await?,
                _ => return Ok(()),
            }
        }
    }

    /// The next `n` bytes of the answer.
    async fn receive(&mut self, n: usize) -> Result<Vec<u8>, String> {
        while self.input.len() < n {
            let failed = |e: TransportError| format!("Failed to receive SOCKS response: {e}");
            match self.transport.read(&mut self.input).map_err(failed)? {
                Progress::Done => {}
                Progress::Blocked => self.wait(libc::EPOLLIN).await?,
                Progress::End => {
                    return Err("Failed to receive SOCKS response, proxy closed connection".into());
                }
            }
        }
        Ok(self.input.drain(..n).collect())
    }

    async fn version_4(
        &mut self,
        user: &str,
        host: &str,
        port: u16,
        remote_dns: bool,
    ) -> Result<(), String> {
        if user.len() > 255 {
            return Err("Too long SOCKS proxy username".into());
        }
        let mut request = vec![4, 1];
        request.extend(port.to_be_bytes());
        if remote_dns {
            // An address that cannot be, and that has the proxy look for a name.
            request.extend([0, 0, 0, 1]);
        } else {
            let addresses = resolve(host, port, self.deadline)
                .await
                .ok_or_else(|| format!("Could not resolve host: {host}"))?;
            let v4 = addresses.iter().find_map(|a| match a.ip() {
                IpAddr::V4(a) => Some(a),
                IpAddr::V6(_) => None,
            });
            let v4 = v4.ok_or_else(|| format!("SOCKS4 connection to {host} not supported"))?;
            request.extend(v4.octets());
        }
        request.extend(user.as_bytes());
        request.push(0);
        if remote_dns {
            if host.len() > 255 {
                return Err("SOCKS4: too long hostname".into());
            }
            request.extend(host.as_bytes());
            request.push(0);
        }
        self.send(&request).await?;

        let r = self.receive(8).await?;
        if r[0] != 0 {
            return Err("SOCKS4 reply has wrong version, version should be 0.".into());
        }
        let why = match r[1] {
            90 => return Ok(()),
            91 => "request rejected or failed.",
            92 => "request rejected because SOCKS server cannot connect to identd on the client.",
            93 => {
                "request rejected because the client program and identd report different user-ids."
            }
            _ => "Unknown.",
        };
        let port = u16::from_be_bytes([r[2], r[3]]);
        Err(format!(
            "[SOCKS] cannot complete SOCKS4 connection to {}.{}.{}.{}:{port}. ({}), {why}",
            r[4], r[5], r[6], r[7], r[1]
        ))
    }

    async fn version_5(
        &mut self,
        credentials: Option<(&str, &str)>,
        host: &str,
        port: u16,
        remote_dns: bool,
    ) -> Result<(), String> {
        if remote_dns && host.len() > 255 {
            return Err("SOCKS5: the destination hostname is too long to be resolved remotely by the proxy.".into());
        }
        self.send(if credentials.is_some() {
            &[5, 2, 0, 2]
        } else {
            &[5, 1, 0]
        })
        .await?;
        match self.receive(2).await?[..] {
            [5, 0] => {}
            [5, 2] => {
                let (user, password) = credentials.unwrap_or_default();
                for (what, s) in [("username", user), ("password", password)] {
                    if s.len() > 255 {
                        return Err(format!("Excessive {what} length for proxy auth"));
                    }
                }
                let mut request = vec![1, user.len() as u8];
                request.extend(user.as_bytes());
                request.push(password.len() as u8);
                request.extend(password.as_bytes());
                self.send(&request).await?;
                let r = self.receive(2).await?;
                if r[1] != 0 {
                    return Err(format!(
                        "User was rejected by the SOCKS5 server ({} {}).",
                        r[0], r[1]
                    ));
                }
            }
            [5, 255] => return Err("No authentication method was acceptable.".into()),
            [5, _] => return Err("Unknown SOCKS5 mode attempted to be used by server.".into()),
            _ => return Err("Received invalid version in initial SOCKS5 response.".into()),
        }

        let mut request = vec![5, 1, 0];
        let address = if remote_dns {
            host.parse().ok()
        } else {
            let first = resolve(host, port, self.deadline)
                .await
                .and_then(|l| l.first().map(SocketAddr::ip));
            Some(first.ok_or_else(|| format!("Could not resolve host: {host}"))?)
        };
        match address {
            Some(IpAddr::V4(a)) => {
                request.push(1);
                request.extend(a.octets());
            }
            Some(IpAddr::V6(a)) => {
                request.push(4);
                request.extend(a.octets());
            }
            None => {
                request.extend([3, host.len() as u8]);
                request.extend(host.as_bytes());
            }
        }
        request.extend(port.to_be_bytes());
        self.send(&request).await?;

        // The address in it is that from which the proxy connects. Nobody wants to know it.
        let r = self.receive(5).await?;
        if r[0] != 5 {
            return Err("SOCKS5 reply has wrong version, version should be 5.".into());
        }
        if r[1] != 0 {
            return Err(format!(
                "cannot complete SOCKS5 connection to {host}. ({})",
                r[1]
            ));
        }
        let length = match r[3] {
            1 => 4,
            3 => usize::from(r[4]) + 1,
            4 => 16,
            _ => return Err("SOCKS5 reply has wrong address type.".into()),
        };
        self.receive(length + 2 - 1).await?;
        Ok(())
    }
}

/// `transport` leads to the proxy, and to the server after this.
pub async fn connect_through(
    transport: &mut Transport,
    proxy: &Proxy,
    url: &Url,
    start: Usec,
    deadline: Usec,
) -> Result<(), String> {
    let mut dialog = Dialog {
        transport,
        input: Vec::new(),
        start,
        deadline,
    };
    let credentials = proxy
        .url
        .credentials
        .as_deref()
        .map(|c| c.split_once(':').unwrap_or((c, "")));
    let (user, _) = credentials.unwrap_or_default();
    match proxy.kind {
        ProxyKind::Http | ProxyKind::Https => Ok(()),
        ProxyKind::Socks4 => dialog.version_4(user, &url.host, url.port, false).await,
        ProxyKind::Socks4a => dialog.version_4(user, &url.host, url.port, true).await,
        ProxyKind::Socks5 => {
            dialog
                .version_5(credentials, &url.host, url.port, false)
                .await
        }
        ProxyKind::Socks5h => {
            dialog
                .version_5(credentials, &url.host, url.port, true)
                .await
        }
    }
}

#[cfg(test)]
fn connect(
    transport: &mut Transport,
    proxy: &Proxy,
    url: &Url,
    start: Usec,
    deadline: Usec,
) -> Result<(), String> {
    crate::wait::block_on(connect_through(transport, proxy, url, start, deadline))
}

#[cfg(test)]
#[path = "tests/http_socks.rs"]
mod tests;
