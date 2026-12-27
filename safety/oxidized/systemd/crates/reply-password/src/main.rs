//! systemd-reply-password: `src/reply-password/reply-password.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::process::ExitCode;

use sd_basic::fileio::{LONG_LINE_MAX, ReadLineFlags, read_line_full};
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::Erased;
use sd_basic::socket_address::sockaddr_un_set_path;
use sd_basic::socket_util::socket;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::{Errno, Result, log_error_errno, log_full_errno_field};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

fn send_on_socket(fd: BorrowedFd<'_>, socket_name: &str, packet: &[u8]) -> Result {
    let sa = sockaddr_un_set_path(socket_name)
        .map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Specified socket path for AF_UNIX socket invalid, refusing: {socket_name}"
            )
        })?
        .to_raw();
    // SAFETY: the packet and the address are as long as said.
    let sent = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            packet.as_ptr().cast(),
            packet.len(),
            libc::MSG_NOSIGNAL,
            sa.as_ptr(),
            sa.len(),
        )
    };
    Errno::result(sent).map_err(|e| log_error_errno!(e, "Failed to send"))?;
    Ok(())
}

/// The password with a plus in front of it and a NUL at its end.
fn read_password() -> Result<Erased> {
    let stdin = std::io::stdin();
    // Otherwise a second line would be waited for.
    let flags = if isatty_safe(stdin.as_fd()) {
        ReadLineFlags::IS_A_TTY
    } else {
        ReadLineFlags::empty()
    };
    let line = read_line_full(&mut stdin.lock(), LONG_LINE_MAX, flags)
        .map_err(|e| log_error_errno!(e, "Failed to read password"))?
        .ok_or_else(|| log_error_synthetic!(Errno::EIO, "Got EOF while reading password."))?;
    let line = Erased::from(line);
    Ok(Erased::from([b"+", &line[..], b"\0"].concat()))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let args: Vec<_> = argv.iter().map(|a| a.to_string_lossy()).collect();
    let [_, answer, socket_name] = args.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Wrong number of arguments."
        ));
    };
    let packet = match answer.as_ref() {
        "1" => read_password()?,
        "0" => Erased::from(b"-".to_vec()),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid first argument {answer}"
            ));
        }
    };

    let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let fd = socket(libc::AF_UNIX, kind, 0).map_err(|e| log_error_errno!(e, "socket() failed"))?;
    send_on_socket(fd.as_fd(), socket_name, &packet)?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
