//! systemd-ssh-proxy: `src/ssh-generator/ssh-proxy.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use nix::sys::socket::sockopt::ReceiveTimeout;
use nix::sys::socket::{MsgFlags, getsockopt, recv, setsockopt};
use nix::sys::time::{TimeVal, TimeValLike};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::io_util::loop_write;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::path_util::path_join;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_util::{
    Sockaddr, connect, connect_unix_path, send_one_fd_iov, socket, vsock_parse_cid,
    vsock_parse_port,
};
use sd_basic::stat_util::is_socket;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_varlink::json::{self, DispatchFlags, Value, VariantType};
use sd_varlink::{Varlink, dispatch_table, error_to_errno};

const HEADER_READ_TIMEOUT_SEC: i64 = 5;

/// What the multiplexer answers to `CONNECT`, with the port it uses on our side.
const EXPECTED_PREFIX: &[u8] = b"OK ";
const RESPONSE_MAX: usize = "OK 65535\n".len();

/// Hands the connection over to ssh, which wants a single byte along with it.
fn send_socket(fd: BorrowedFd<'_>, family: &str) -> Result {
    // SAFETY: a descriptor that is not open is an error of the call, and nobody closes it meanwhile.
    let stdout = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
    send_one_fd_iov(stdout, Some(fd), &[0], 0)
        .map_err(|e| log_error_errno!(e, "Failed to send socket via STDOUT"))?;
    log_debug!("Successfully sent {family} socket via STDOUT.");
    Ok(())
}

fn process_vsock_cid(cid: u32, port: &str) -> Result {
    let port = vsock_parse_port(port).inspect_err(|r| {
        log_error_errno_field!(r, "Failed to parse vsock port: {port}");
    })?;
    let fd = socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_error_errno!(e, "Failed to allocate AF_VSOCK socket"))?;
    connect(fd.as_fd(), &Sockaddr::Vsock { cid, port })
        .map_err(|e| log_error_errno!(e, "Failed to connect to vsock:{cid}:{port}"))?;
    send_socket(fd.as_fd(), "AF_VSOCK")
}

fn process_vsock_string(host: &str, port: &str) -> Result {
    let cid = vsock_parse_cid(host).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse vsock cid: {host}");
    })?;
    if cid == libc::VMADDR_CID_ANY {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot use VMADDR_CID_ANY to connect to a remote host."
        ));
    }
    process_vsock_cid(cid, port)
}

/// The path is absolute, whether it looks like that or not, unless it starts with a dot.
fn connect_unix(path: &str) -> Result<(OwnedFd, String)> {
    let path = if path.starts_with('/') || path.starts_with("./") {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let fd = socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_error_errno!(e, "Failed to allocate AF_UNIX socket"))?;
    connect_unix_path(fd.as_fd(), AT_FDCWD, &path)
        .map_err(|e| log_error_errno!(e, "Failed to connect to AF_UNIX socket {path}"))?;
    Ok((fd, path))
}

fn process_unix(path: &str) -> Result {
    let (fd, _) = connect_unix(path)?;
    send_socket(fd.as_fd(), "AF_UNIX")
}

/// As a C string.
fn text(b: &[u8]) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Reads what was peeked at already, so that it is gone.
fn discard(fd: &OwnedFd, buf: &mut [u8], path: &str) -> Result<usize> {
    let expected = buf.len();
    let n = recv(fd.as_raw_fd(), buf, MsgFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to discard OK PORT response from {path}"))?;
    if n != expected {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Short read while discarding OK PORT response from {path}"
        ));
    }
    Ok(n)
}

/// Consumes the response, if there is one. Anything else is for ssh, unless a part was taken out of the socket already, as
/// is needed to see what follows: `MSG_PEEK` ignores `SO_RCVLOWAT` for `AF_UNIX`, and `SO_PEEK_OFF` is broken from Linux 4.3
/// until commit 7bf3a476ce43 in 6.18.
fn skip_ok_port_res_internal(fd: &OwnedFd, path: &str, port: &str) -> Result {
    let mut buf = [0u8; RESPONSE_MAX];
    let (mut received, mut available, mut pos) = (0, 0, 0);

    loop {
        if pos >= available {
            if available >= buf.len() {
                if received == 0 {
                    log_debug!(
                        "Received too many bytes while waiting for OK PORT response from {path}\nAssume the multiplexer is not sending OK PORT."
                    );
                    return Ok(());
                }
                return Err(log_error_synthetic!(
                    Errno::EIO,
                    "Received too many bytes while waiting for OK PORT response from {path}"
                ));
            }
            if available > received {
                let n = discard(fd, &mut buf[received..available], path)?;
                log_debug!(
                    "Successfully discarded {n} bytes of response: {}",
                    text(&buf[received..available])
                );
                received = available;
            }

            match recv(fd.as_raw_fd(), &mut buf[available..], MsgFlags::MSG_PEEK) {
                Ok(0) => {
                    log_debug!("Connection closed while waiting for OK PORT response from {path}");
                    if received == 0 {
                        log_debug!(
                            "No data received, which means the connecting port is not open."
                        );
                        return Err(log_error_synthetic!(
                            Errno::ECONNREFUSED,
                            "Port {port} on {path} is not open"
                        ));
                    }
                    return Err(log_error_synthetic!(
                        Errno::EIO,
                        "Connection closed before full OK PORT response received from {path}."
                    ));
                }
                Ok(n) => available += n,
                Err(Errno::EAGAIN) if received == 0 => {
                    log_debug!(
                        "Timeout while waiting for OK PORT response from {path}\nAssume the multiplexer will not send OK PORT."
                    );
                    return Ok(());
                }
                Err(Errno::EAGAIN) => {
                    return Err(log_error_synthetic!(
                        Errno::EIO,
                        "Timed out to receive OK PORT from {path}"
                    ));
                }
                Err(e) => {
                    return Err(log_error_errno!(e, "Failed to receive OK from {path}"));
                }
            }
        }

        if EXPECTED_PREFIX.get(pos).is_some_and(|c| *c != buf[pos]) {
            if received == 0 {
                log_debug!(
                    "Received response does not start with expected OK PORT response from {path}\nAssume the multiplexer will not send OK PORT."
                );
                return Ok(());
            }
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Received invalid response while waiting for OK PORT from {path}"
            ));
        }
        pos += 1;
        if buf[pos - 1] == b'\n' {
            break;
        }
    }

    if received < pos {
        discard(fd, &mut buf[received..pos], path)?;
        log_debug!(
            "Successfully discarded response from {path}: {}",
            text(&buf[..pos])
        );
    }
    Ok(())
}

fn skip_ok_port_res(fd: &OwnedFd, path: &str, port: &str) -> Result {
    let old = getsockopt(fd, ReceiveTimeout)
        .map_err(|e| log_error_errno!(e, "Failed to get socket receive timeout for {path}"))?;
    setsockopt(
        fd,
        ReceiveTimeout,
        &TimeVal::seconds(HEADER_READ_TIMEOUT_SEC),
    )
    .map_err(|e| log_error_errno!(e, "Failed to set socket receive timeout for {path}"))?;

    skip_ok_port_res_internal(fd, path, port)?;

    setsockopt(fd, ReceiveTimeout, &old)
        .map_err(|e| log_error_errno!(e, "Failed to restore socket receive timeout for {path}"))
}

/// The protocol is that of
/// <https://github.com/cloud-hypervisor/cloud-hypervisor/blob/main/docs/vsock.md> and
/// <https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md>
fn process_vsock_mux(path: &str, port: &str) -> Result {
    let (fd, path) = connect_unix(path)?;
    loop_write(fd.as_fd(), format!("CONNECT {port}\n"))
        .map_err(|e| log_error_errno!(e, "Failed to send CONNECT to {path}:{port}"))?;
    skip_ok_port_res(&fd, &path, port)?;
    send_socket(fd.as_fd(), "AF_UNIX")
}

/// `ESRCH`, without a message, if machined does not know the machine.
fn fetch_machine(machine: &str, scope: RuntimeScope) -> Result<Value> {
    let addr = runtime_directory_generic(scope, "systemd/machine/io.systemd.Machine")?;
    let mut vl = Varlink::connect_address(&addr)
        .map_err(|e| log_error_errno!(e, "Failed to connect to machined on {addr}"))?;
    let reply = vl
        .call_full(
            "io.systemd.Machine.List",
            json::Builder::new().string("name", machine),
        )
        .map_err(|e| {
            log_error_errno!(e, "Failed to issue io.systemd.Machine.List() varlink call")
        })?;
    let Some(error_id) = &reply.error_id else {
        return Ok(reply.parameters);
    };
    if error_id == "io.systemd.Machine.NoSuchMachine" {
        return Err(Errno::ESRCH);
    }
    Err(match error_to_errno(error_id, &reply.parameters) {
        Errno::EBADR => log_error_errno_field!(
            Errno::EBADR,
            "Failed to issue io.systemd.Machine.List() varlink call: {error_id}"
        ),
        e => log_error_errno!(e, "Failed to issue io.systemd.Machine.List() varlink call"),
    })
}

struct Machine {
    cid: u32,
    class: Option<String>,
    service: Option<String>,
}

static MACHINE_TABLE: &[json::DispatchField<Machine>] = dispatch_table! { Machine;
    "vSockCid", VariantType::Unsigned, json::dispatch_uint32, cid,     0;
    "class",    VariantType::String,   json::dispatch_string, class,   json::MANDATORY;
    "service",  VariantType::String,   json::dispatch_string, service, 0;
};

fn process_machine(machine: &str, port: &str) -> Result {
    let mut scope = RuntimeScope::User;
    let mut result = fetch_machine(machine, scope);
    if result == Err(Errno::ESRCH) {
        scope = RuntimeScope::System;
        result = fetch_machine(machine, scope);
    }
    let result = result?;

    let mut p = Machine {
        cid: libc::VMADDR_CID_ANY,
        class: None,
        service: None,
    };
    json::dispatch(
        &result,
        MACHINE_TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .map_err(|e| log_error_errno!(e.errno, "Failed to parse Varlink reply"))?;
    let class = p.class.as_deref().unwrap_or_default();

    if class == "container" {
        if p.service.as_deref() != Some("systemd-nspawn") {
            return Err(log_error_synthetic!(
                Errno::EMEDIUMTYPE,
                "Don't know how to SSH into '{}' container {machine}.",
                p.service.as_deref().unwrap_or("(null)")
            ));
        }
        let path = runtime_directory_generic(scope, "systemd/nspawn")
            .map_err(|e| log_error_errno!(e, "Failed to determine runtime directory"))?;
        let path = path_join(&[&path, machine, "unix-export", "ssh"]);
        let found = is_socket(&path).map_err(|e| {
            log_error_errno!(e, "Failed to check if '{path}' exists and is a socket")
        })?;
        if !found {
            return Err(log_error_synthetic!(
                Errno::ENOENT,
                "'{path}' does not exist or is not a socket, are sshd and systemd-ssh-generator installed and enabled in the container?"
            ));
        }
        return process_unix(&path);
    }

    if class != "vm" {
        return Err(log_error_synthetic!(
            Errno::EMEDIUMTYPE,
            "Don't know how to SSH into machine {machine} with class '{class}'."
        ));
    }
    if p.cid == libc::VMADDR_CID_ANY {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Machine {machine} has no AF_VSOCK CID assigned."
        ));
    }
    process_vsock_cid(p.cid, port)
}

fn startswith_sep<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.strip_prefix(prefix)?.strip_prefix(['/', '%'])
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let argv: Vec<_> = argv.iter().map(|a| a.to_string_lossy()).collect();
    let [_, host, port] = argv.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected two arguments: host and port."
        ));
    };

    let r = if let Some(p) = startswith_sep(host, "vsock") {
        process_vsock_string(p, port)
    } else if let Some(p) = startswith_sep(host, "unix") {
        process_unix(p)
    } else if let Some(p) = startswith_sep(host, "vsock-mux") {
        process_vsock_mux(p, port)
    } else if let Some(p) = startswith_sep(host, "machine") {
        process_machine(p, port)
    } else {
        Err(log_error_synthetic!(
            Errno::EINVAL,
            "Don't know how to parse host name specification: {host}"
        ))
    };
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
