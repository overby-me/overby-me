//! `sd_journal_stream_fd()`: a stream whose lines become log messages.

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;

use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::io_util::loop_write;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::unit_name::unit_instance_is_valid;
use sd_basic::{Errno, Result};

/// So that a file name with a machine ID and a dot in front has room for it.
const LOG_NAMESPACE_MAX: usize = 255 - 32 - 1;

pub fn log_namespace_name_valid(s: &str) -> bool {
    string_is_safe(s, StringSafeFlags::FILENAME)
        && s.len() <= LOG_NAMESPACE_MAX
        && unit_instance_is_valid(s)
}

pub fn sd_journal_stream_fd_with_namespace(
    namespace: Option<&str>,
    identifier: Option<&str>,
    priority: i32,
    level_prefix: bool,
) -> Result<OwnedFd> {
    // With $LOG_NAMESPACE we are in a mount namespace in which the default
    // socket is that of the log namespace.
    let env = secure_getenv("LOG_NAMESPACE");
    let namespace = match (namespace, &env) {
        (Some(n), Some(env)) if n != env => return Err(Errno::EREMOTE),
        (Some(_), Some(_)) => None,
        (n, _) => n,
    };
    let path = match namespace {
        None => "/run/systemd/journal/stdout".to_string(),
        Some(n) if log_namespace_name_valid(n) => format!("/run/systemd/journal.{n}/stdout"),
        Some(_) => return Err(Errno::EINVAL),
    };

    let stream = UnixStream::connect(path).map_err(|e| errno_of(&e))?;
    stream
        .shutdown(std::net::Shutdown::Read)
        .map_err(|e| errno_of(&e))?;
    let _ = sd_basic::socket_util::fd_inc_sndbuf(stream.as_fd(), 8 * 1024 * 1024);

    // Identifier, unit, priority, level prefix, then whether to forward to
    // syslog, kmsg and the console.
    let identifier = identifier.unwrap_or("");
    let header = format!(
        "{identifier}\n\n{priority}\n{}\n0\n0\n0\n",
        level_prefix as i32
    );
    loop_write(stream.as_fd(), header)?;
    Ok(stream.into())
}
