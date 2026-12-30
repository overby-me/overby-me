//! systemd-driver-host, which upstream has not: the process for a driver in C, so that the program that needs it does not have to load one. See
//! "Drivers in a process of their own" in docs/ARCHITECTURE.md.
//!
//! ```text
//! systemd-driver-host pkcs11 [--server-address ADDRESS] [--] MODULE
//! systemd-driver-host tcti FILE...
//! ```
//!
//! Standard input is a socket with the program at the other end, and nobody else calls this. It speaks the protocol of `p11-kit remote`, so either can
//! stand in for the other, or the one in `sd_driver::tcti`.

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitCode;

use nix::sys::prctl::{set_dumpable, set_pdeathsig};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::unistd::{dup2_stdin, dup2_stdout};
use sd_basic::errno::errno_of;
use sd_basic::process_util::safe_mlockall;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_driver::Connection;
use sd_driver::tcti::{self, first_of};
use sd_driver_loader::pkcs11::Driver;
use sd_driver_loader::tcti::Module;
use sd_pkcs11::{Error, Library};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

extern "C" fn nothing(_: libc::c_int) {}

/// A driver has secrets, and does not outlive the program that uses it.
fn protect() -> nix::Result<()> {
    // As the programs do that open disks, or the PIN and the key could get into the swap from here.
    let _ = safe_mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT);
    set_dumpable(false)?;
    set_pdeathsig(Signal::SIGKILL)?;
    // The program at the other end decides what these mean, as it does for a library in its process. This is no SIG_IGN, which programs that the
    // driver starts would inherit.
    let action = SigAction::new(
        SigHandler::Handler(nothing),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    for signal in [
        Signal::SIGHUP,
        Signal::SIGINT,
        Signal::SIGQUIT,
        Signal::SIGTERM,
    ] {
        // SAFETY: the function does nothing.
        unsafe { sigaction(signal, &action) }?;
    }
    Ok(())
}

/// What the driver reads or prints must not get into the socket.
fn take_socket() -> std::io::Result<OwnedFd> {
    let socket = std::io::stdin().as_fd().try_clone_to_owned()?;
    let kind = nix::sys::stat::fstat(&socket)?;
    if kind.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    dup2_stdin(File::open("/dev/null")?)?;
    dup2_stdout(std::io::stderr())?;
    Ok(socket)
}

fn pkcs11(connection: &Connection, arguments: &[OsString]) -> Result<std::io::Result<()>> {
    let mut server_address = None;
    let mut module = None;
    let mut arguments = arguments.iter();
    while let Some(a) = arguments.next() {
        match a.as_bytes() {
            b"--server-address" => {
                server_address = arguments
                    .next()
                    .and_then(|a| CString::new(a.as_bytes()).ok());
            }
            b"--" => module = arguments.next(),
            _ => module = Some(a),
        }
    }
    let module =
        module.ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "No module specified."))?;
    let strerror = |rv| Error(rv).to_string();
    let library = Driver::open(Path::new(module), server_address.as_deref(), strerror)
        .map_err(Error)
        // SAFETY: that is what the driver has, and it owns them.
        .map(|d| unsafe { Library::new(d.functions(), Box::new(d)) });
    Ok(sd_pkcs11::serve(connection, &library))
}

fn transport(connection: &Connection, files: &[OsString]) -> std::io::Result<()> {
    let files: Vec<&str> = files.iter().filter_map(|f| f.to_str()).collect();
    tcti::serve(connection, |param| {
        first_of(&files, |file| Module::open(file, param.as_deref()))
    })
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    protect().map_err(|e| {
        log_error_errno!(Errno::from_raw(e as i32), "Failed to protect this process")
    })?;
    let socket = take_socket().map_err(|e| {
        log_error_errno!(
            errno_of(&e),
            "This program is started by others, with a socket as standard input"
        )
    })?;
    let connection = Connection::from(socket);
    // Before the parent death signal was set, nobody would have told us.
    if !connection.is_open() {
        return Ok(0);
    }
    let mut argv = argv.into_iter().skip(1);
    let kind = argv.next();
    let arguments: Vec<_> = argv.collect();
    let served = match kind.as_ref().map(|k| k.as_bytes()) {
        Some(b"pkcs11") => pkcs11(&connection, &arguments)?,
        Some(b"tcti") => transport(&connection, &arguments),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown kind of driver."
            ));
        }
    };
    served
        .map(|()| 0)
        .map_err(|e| log_debug_errno!(errno_of(&e), "Lost the program that uses the driver"))
}

fn main() -> ExitCode {
    main_function(run)
}
