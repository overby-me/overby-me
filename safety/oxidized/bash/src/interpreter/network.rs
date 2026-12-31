//! `/dev/tcp/HOST/PORT` and `/dev/udp/HOST/PORT`, which exist in redirections only.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::{IntoRawFd, RawFd};

pub enum Problem {
    /// The part of the path that has no meaning, and why.
    Name(String, String),
    Connection(io::Error),
}

/// None if the path is not one of these.
pub fn connect(path: &str) -> Option<Result<RawFd, Problem>> {
    let (rest, protocol) = [("/dev/tcp/", "tcp"), ("/dev/udp/", "udp")]
        .into_iter()
        .find_map(|(prefix, protocol)| Some((path.strip_prefix(prefix)?, protocol)))?;
    let (host, service) = rest.split_once('/')?;
    Some(connect_to(host, service, protocol))
}

fn connect_to(host: &str, service: &str, protocol: &str) -> Result<RawFd, Problem> {
    let port = port_of(service, protocol).ok_or_else(|| {
        let reason = "Servname not supported for ai_socktype";
        Problem::Name(service.to_string(), reason.to_string())
    })?;
    let addresses = (host, port).to_socket_addrs().map_err(|e| {
        let reason = e.to_string();
        let reason = reason.rsplit(": ").next().unwrap_or_default();
        Problem::Name(host.to_string(), reason.to_string())
    })?;
    let mut problem = io::Error::from_raw_os_error(libc::EINVAL);
    for address in addresses {
        let socket = match protocol {
            "tcp" => TcpStream::connect(address).map(IntoRawFd::into_raw_fd),
            _ => connect_udp(address).map(IntoRawFd::into_raw_fd),
        };
        match socket {
            Ok(socket) => return Ok(socket),
            Err(e) => problem = e,
        }
    }
    Err(Problem::Connection(problem))
}

fn connect_udp(address: SocketAddr) -> io::Result<UdpSocket> {
    let any = if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(any)?;
    socket.connect(address)?;
    Ok(socket)
}

/// A number, or a name such as `http`.
fn port_of(service: &str, protocol: &str) -> Option<u16> {
    if let Ok(number) = service.parse::<u32>() {
        // The higher bits are lost in bash too.
        return Some(number as u16);
    }
    let services = std::fs::read_to_string("/etc/services").ok()?;
    services.lines().find_map(|line| {
        let mut words = line.split('#').next()?.split_whitespace();
        let (name, port) = (words.next()?, words.next()?);
        let (port, its_protocol) = port.split_once('/')?;
        let is_it = its_protocol == protocol && (name == service || words.any(|w| w == service));
        port.parse().ok().filter(|_| is_it)
    })
}

#[cfg(test)]
mod tests {
    use super::{Problem, connect, port_of};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::fd::FromRawFd;

    #[test]
    fn connects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connection = connect(&format!("/dev/tcp/127.0.0.1/{port}")).unwrap();
        let mut connection = unsafe { File::from_raw_fd(connection.ok().unwrap()) };
        let (mut peer, _) = listener.accept().unwrap();
        connection.write_all(b"ping").unwrap();
        let mut answer = [0; 4];
        peer.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"ping");
    }

    #[test]
    fn leaves_other_paths_alone() {
        assert!(connect("/dev/tcp/localhost").is_none());
        assert!(connect("/dev/null").is_none());
        let problem = connect("/dev/tcp/127.0.0.1/x/y").unwrap();
        assert!(matches!(problem, Err(Problem::Name(name, _)) if name == "x/y"));
        assert_eq!(port_of("65616", "tcp"), Some(80));
    }
}
