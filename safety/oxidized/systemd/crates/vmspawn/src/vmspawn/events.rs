//! What the event loop of vmspawn.c handles besides QEMU's protocol: messages of the guest, signals, and the end of processes.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use nix::sys::socket::{SockFlag, accept4};
use sd_basic::constants::NOTIFY_BUFFER_MAX;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::{errno_is_transient, errno_of};
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::machine_credential::{MachineCredentialContext, machine_credential_add};
use sd_basic::parse_util::safe_atou8;
use sd_basic::pidref::{PidRef, pidref_kill};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::signal_util::signal_to_string;
use sd_basic::socket_address::{Sockaddr, bind, getsockname};
use sd_basic::socket_util::socket;
use sd_basic::strv::{strv_contains, strv_find_startswith, strv_split};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_info, log_warning, log_warning_errno,
};
use sd_bus::bus_internal::bus_address_escape;
use sd_bus::{Bus, Error};
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, BUS_SYSTEMD_MGR, bus_call_method};
use sd_daemon_shared::event_source::ChildStatus;
use sd_event::Fired;
use sd_shared::log_error_synthetic;

use super::VirtualMachine;

/// The port of the guest's ssh, on AF_VSOCK.
const SSH_PORT: u32 = 22;

/// How to reach the service manager in the guest.
pub struct SshInfo {
    pub cid: u32,
    pub private_key_path: String,
}

/// A socket for messages of the guest, on any free port.
pub fn open_vsock() -> Result<OwnedFd> {
    let fd = socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_error_errno!(e, "Failed to open AF_VSOCK socket"))?;
    let address = Sockaddr::Vsock {
        cid: libc::VMADDR_CID_ANY,
        port: libc::VMADDR_PORT_ANY,
    };
    bind(fd.as_fd(), &address).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to bind to VSOCK address {}:{}",
            libc::VMADDR_CID_ANY,
            libc::VMADDR_PORT_ANY
        )
    })?;
    listen(fd.as_fd()).map_err(|e| log_error_errno!(e, "Failed to listen on VSOCK"))?;
    Ok(fd)
}

/// With the longest queue that the kernel allows.
pub fn listen(fd: BorrowedFd<'_>) -> Result {
    // SAFETY: takes numbers only.
    Errno::result(unsafe { libc::listen(fd.as_raw_fd(), libc::c_int::MAX) }).map(drop)
}

/// Tells the guest where to send its messages.
pub fn add_vsock_credential(
    credentials: &mut MachineCredentialContext,
    vsock_fd: BorrowedFd<'_>,
) -> Result {
    let Sockaddr::Vsock { port, .. } = getsockname(vsock_fd)? else {
        return Err(Errno::EAFNOSUPPORT);
    };
    let value = format!("vsock-stream:{}:{port}", libc::VMADDR_CID_HOST);
    machine_credential_add(credentials, "vmm.notify_socket", value.into())
}

/// Reads as much of a message as there is. `None` if there is more to come.
fn read_vsock_notify(buffer: &mut Vec<u8>, mut fd: &File) -> Result<Option<String>> {
    let mut chunk = [0; NOTIFY_BUFFER_MAX + 1];
    loop {
        let room = chunk.len() - buffer.len();
        let n = match fd.read(&mut chunk[..room]) {
            Ok(n) => n,
            Err(e) if errno_is_transient(errno_of(&e)) => return Ok(None),
            Err(e) => {
                return Err(log_error_errno!(
                    errno_of(&e),
                    "Failed to read notification message"
                ));
            }
        };
        if n == 0 {
            break;
        }
        if n >= room {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Received notify message exceeded maximum size."
            ));
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
    let end = buffer.iter().position(|b| *b == 0);
    let text = &buffer[..end.unwrap_or(buffer.len())];
    Ok(Some(String::from_utf8_lossy(text).into_owned()))
}

fn dispatch_notify_message(m: &mut VirtualMachine, message: &str) {
    let tags = strv_split(message, Some("\n\r"));
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Received notification message with tags: {}",
            tags.join(" ")
        );
    }

    let status = strv_find_startswith(&tags, "STATUS=");
    if let Some(status) = status {
        let _ = sd_notify(false, &format!("STATUS=VM running: {status}"));
    }
    if strv_contains(&tags, "READY=1") {
        if let Err(e) = sd_notify(false, "READY=1") {
            log_warning_errno!(e, "Failed to send readiness notification, ignoring");
        }
        if status.is_none() {
            let _ = sd_notify(false, "STATUS=VM running.");
        }
    }
    if let Some(p) = strv_find_startswith(&tags, "EXIT_STATUS=") {
        match safe_atou8(p) {
            Ok(k) => m.exit_status = Some(k),
            Err(e) => {
                log_warning_errno!(e, "Failed to parse exit status from {p}, ignoring");
            }
        }
    }
}

fn vmspawn_dispatch_vsock_connections(
    m: &mut VirtualMachine,
    fd: &OwnedFd,
    revents: u32,
) -> Result {
    if revents != libc::EPOLLIN as u32 {
        log_warning!("Got unexpected poll event for VSOCK fd.");
        return Ok(());
    }
    let conn = match accept4(
        fd.as_raw_fd(),
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
    ) {
        Ok(conn) => conn,
        Err(e) if errno_is_transient(e) => return Ok(()),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to accept connection from VSOCK connection, ignoring"
            );
            return Ok(());
        }
    };
    // SAFETY: the descriptor is new.
    let conn = Rc::new(unsafe { File::from_raw_fd(conn) });
    let raw = conn.as_raw_fd();
    let buffer = std::cell::RefCell::new(Vec::new());
    let source = m
        .daemon
        .event
        .add_io(
            raw,
            libc::EPOLLIN as u32,
            Rc::new(move |m: &mut VirtualMachine, source, _| {
                let r = read_vsock_notify(&mut buffer.borrow_mut(), &conn);
                if !matches!(r, Ok(None)) {
                    m.daemon.event.remove(source);
                }
                if let Some(message) = r? {
                    dispatch_notify_message(m, &message);
                }
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate notify connection event source"))?;
    m.daemon
        .event
        .set_description(source, "vmspawn-notify-socket-connection");
    Ok(())
}

/// Takes messages of the guest's service manager: each has a connection of its own.
pub fn setup_notify_parent(m: &mut VirtualMachine, fd: OwnedFd) -> Result {
    let raw = fd.as_raw_fd();
    let source = m
        .daemon
        .event
        .add_io(
            raw,
            libc::EPOLLIN as u32,
            Rc::new(move |m, _, fired| match fired {
                Fired::Io { revents, .. } => vmspawn_dispatch_vsock_connections(m, &fd, revents),
                _ => Ok(()),
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate notify socket event source"))?;
    m.daemon
        .event
        .set_description(source, "vmspawn-notify-socket-listen");
    Ok(())
}

fn bus_open_in_machine(info: &SshInfo) -> Result<Bus> {
    let ssh = secure_getenv("SYSTEMD_SSH").unwrap_or_else(|| "ssh".into());
    // -x: no forwarding of X11, -T: no terminal
    let address = format!(
        "unixexec:path={},argv1=-xT,argv2=-o,argv3=IdentitiesOnly yes,argv4=-o,argv5=IdentityFile={},argv6=-p,\
         argv7={SSH_PORT},argv8=--,argv9=root@vsock/{},argv10=systemd-stdio-bridge",
        bus_address_escape(&ssh),
        info.private_key_path,
        info.cid
    );
    let bus = Bus::new();
    bus.set_address(address)?;
    bus.set_bus_client(true)?;
    bus.set_trusted(true)?;
    bus.set_runtime_scope(RuntimeScope::System)?;
    bus.start()?;
    Ok(bus)
}

/// Asks the guest to power off, by way of logind, which respects inhibitors, or else the service manager itself.
fn power_off(info: &SshInfo) -> bool {
    let bus = match bus_open_in_machine(info) {
        Ok(bus) => bus,
        Err(e) => {
            log_warning_errno!(e, "Failed to connect to VM to forward signal, ignoring");
            return false;
        }
    };
    let failed = |what: &str, e: Error| {
        log_warning!(
            "Failed to shutdown VM via {what}, ignoring: {}",
            e.bus_error_message()
        );
    };
    let r = match bus_call_method(&bus, &BUS_LOGIN_MGR, "PowerOff", &(false,)) {
        Ok(_) => Ok(()),
        Err(e) => {
            failed("logind", e);
            bus_call_method(&bus, &BUS_SYSTEMD_MGR, "PowerOff", &())
                .map(drop)
                .map_err(|e| failed("systemd", e))
        }
    };
    if r.is_ok() {
        log_info!("Requested powering off VM through D-Bus.");
    }
    bus.flush_close();
    r.is_ok()
}

/// A signal to us is meant for the guest. If that cannot be told QEMU is killed, and with the next signal we end without waiting
/// for it.
pub fn shutdown_vm_graceful(m: &mut VirtualMachine) {
    if m.ssh_info.as_ref().is_some_and(power_off) {
        return;
    }
    // It does not work, so there is no point in another attempt.
    m.ssh_info = None;

    if !m.killed {
        match pidref_kill(&m.pid, libc::SIGKILL) {
            Err(e) => {
                log_warning_errno!(e, "Failed to kill qemu, terminating");
            }
            Ok(()) => {
                m.killed = true;
                log_info!(
                    "Trying to halt qemu. Send SIGTERM again to trigger vmspawn to immediately terminate."
                );
                return;
            }
        }
    }
    m.daemon.exit(0);
}

/// Ends us, whether it was QEMU or one that it needs.
pub fn on_child_exit(m: &mut VirtualMachine, _child: &PidRef, si: ChildStatus) {
    let ChildStatus { pid, status, .. } = si;
    let r = match si.code {
        libc::CLD_EXITED => {
            if status == 0 {
                log_debug!("Child process {pid} exited successfully.");
            } else {
                log_error!("Child process {pid} died with a failure exit status {status}.");
            }
            m.daemon.exit(status);
            return;
        }
        libc::CLD_KILLED => {
            log_error_synthetic!(
                Errno::EPROTO,
                "Child process {pid} was killed by signal {}.",
                signal_to_string(status)
            )
        }
        libc::CLD_DUMPED => log_error_synthetic!(
            Errno::EPROTO,
            "Child process {pid} dumped core by signal {}.",
            signal_to_string(status)
        ),
        code => log_error_synthetic!(Errno::EPROTO, "Got unexpected exit code {code} from child."),
    };
    m.daemon.exit_on_failure(Err(r));
}
