//! What systemd's own services add to the Varlink library.

use crate::json::{Builder, Value};
use crate::sd_varlink::{ERROR_PERMISSION_DENIED, Reply, Step, Varlink, error_to_errno};
use crate::socket_util::borrow;
use crate::varlink_server::{Link, Server, ServerFlags};
use nix::poll::{PollFd, PollFlags, ppoll};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};
use nix::sys::time::TimeSpec;
use sd_basic::errno::{errno_is_ioctl_not_supported, errno_of};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::pidref::{PidRef, pidref_set_pid, pidref_set_pidfd_consume};
use sd_basic::socket_util::connect_unix_path;
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_sub_unsigned};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;

const EXECUTE_SOCKETS_MAX: usize = 255;

/// Calls a method. If it fails for whatever reason, that is logged as an error.
pub fn varlink_call_and_log(
    v: &mut Varlink,
    method: &str,
    parameters: impl Into<Value>,
) -> Result<Value> {
    let reply = v.call_full(method, parameters).inspect_err(|e| {
        log_error_errno!(e, "Failed to issue {method}() varlink call");
    })?;
    let Some(error_id) = &reply.error_id else {
        return Ok(reply.parameters);
    };
    let e = error_to_errno(error_id, &reply.parameters);
    if e == Errno::EBADR {
        log_error_errno_field!(
            Errno::EBADR,
            "Failed to issue {method}() varlink call: {error_id}"
        );
        return Err(e);
    }
    Err(log_error_errno!(
        e,
        "Failed to issue {method}() varlink call"
    ))
}

fn for_all<'a, U: 'a>(
    links: impl IntoIterator<Item = &'a Link<U>>,
    f: impl Fn(&Link<U>) -> Result,
) -> Result {
    let mut result = Ok(());
    for link in links {
        result = result.and(f(link));
    }
    result
}

/// Sends the same (non-final) reply to several clients. All get it, even if one of them fails.
pub fn varlink_many_notify<'a, U: 'a>(
    links: impl IntoIterator<Item = &'a Link<U>>,
    parameters: impl Into<Value>,
) -> Result {
    let parameters = parameters.into();
    for_all(links, |link| link.notify(parameters.clone()))
}

/// The same for a final reply.
pub fn varlink_many_reply<'a, U: 'a>(
    links: impl IntoIterator<Item = &'a Link<U>>,
    parameters: impl Into<Value>,
) -> Result {
    let parameters = parameters.into();
    for_all(links, |link| link.reply(parameters.clone()))
}

/// The same for an error. Always fails if there is any client, like [`Link::error`].
pub fn varlink_many_error<'a, U: 'a>(
    links: impl IntoIterator<Item = &'a Link<U>>,
    error_id: &str,
    parameters: impl Into<Value>,
) -> Result {
    let parameters = parameters.into();
    for_all(links, |link| link.error(error_id, parameters.clone()))
}

const PROJECT_VERSION_FULL: &str = "262.2";

pub fn varlink_set_info_systemd<M: 'static, U: Default + 'static>(server: &Server<M, U>) {
    server.set_info(
        "The systemd Project",
        &format!("systemd ({})", sd_basic::log::program_name()),
        &format!("{PROJECT_VERSION_FULL} ({PROJECT_VERSION_FULL})"),
        "https://systemd.io/",
    );
}

/// The kind of server all of systemd's services have.
pub fn varlink_server_new<M: 'static, U: Default + 'static>(flags: ServerFlags) -> Server<M, U> {
    let server = Server::new(flags | ServerFlags::FD_PASSING_INPUT_STRICT);
    varlink_set_info_systemd(&server);
    server
}

/// The process that connected, and whether the kernel vouches for it still being that one. If not
/// it must not be used to authenticate the client.
pub fn varlink_get_peer_pidref<U>(link: &Link<U>) -> Result<(PidRef, bool)> {
    match link.peer_pidfd() {
        Ok(fd) => Ok((pidref_set_pidfd_consume(fd)?, true)),
        Err(e) if errno_is_ioctl_not_supported(e) => Ok((pidref_set_pid(link.peer_pid()?)?, false)),
        Err(e) => Err(e),
    }
}

/// Refuses clients other than root, with a reply that says so.
pub fn varlink_check_privileged_peer<U>(link: &Link<U>) -> Result {
    let uid = link.peer_uid().inspect_err(|e| {
        log_debug_errno!(e, "Failed to get peer UID");
    })?;
    if uid != 0 {
        return link.error(ERROR_PERMISSION_DENIED, Builder::new());
    }
    Ok(())
}

/// Calls a method on all sockets in a directory, or that symlinks there point to, at once, and blocks
/// until all have replied. Components put such links into the directories of others to be told
/// about things.
///
/// `reply` gets the path of the link with each reply, of which there may be several with `more`.
/// Returns how many sockets there were.
pub fn varlink_execute_directory(
    path: &str,
    method: &str,
    parameters: &Value,
    more: bool,
    timeout: Usec,
    mut reply: impl FnMut(&str, Reply) -> Result,
) -> Result<usize> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .map_err(|e| {
            log_debug_errno!(e, "Failed to open '{path}'");
            errno_of(&e)
        })?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink() || t.is_socket()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();

    let mut links = Vec::new();
    for name in names {
        let j = format!("{path}/{name}");
        if links.len() >= EXECUTE_SOCKETS_MAX {
            log_debug!("Too many sockets in directory, skipping '{j}'.");
            continue;
        }
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )?;
        if let Err(e) = connect_unix_path(fd.as_fd(), AT_FDCWD, &j) {
            log_debug_errno!(e, "Failed to connect to '{j}', ignoring");
            continue;
        }
        let mut link = Varlink::connect_fd(fd)?;
        link.set_description(j.as_str());
        link.set_relative_timeout(timeout);
        if more {
            link.observe(method, parameters.clone())?;
        } else {
            link.invoke(method, parameters.clone())?;
        }
        links.push((j, link));
    }
    let n = links.len();

    while !links.is_empty() {
        let mut deadline = USEC_INFINITY;
        for (j, link) in &mut links {
            loop {
                match link.process() {
                    Ok(Step::Idle) => break,
                    Ok(Step::Progress) => {}
                    Ok(Step::Reply(r)) => {
                        if let Err(e) = reply(j, r) {
                            log_debug_errno!(e, "Reply callback returned error, ignoring");
                        }
                    }
                    Err(_) if link.is_connected() => {}
                    Err(_) => break,
                }
            }
            deadline = deadline.min(link.timeout().unwrap_or(USEC_INFINITY));
        }
        links.retain(|(_, link)| !link.is_idle());
        if links.is_empty() {
            break;
        }

        let mut fds = links
            .iter()
            .map(|(_, link)| {
                let fd = link.fd()?;
                // SAFETY: the link has it, and is not touched while we wait.
                let fd = unsafe { borrow(fd) };
                Ok(PollFd::new(
                    fd,
                    PollFlags::from_bits_truncate(link.events()?),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let timeout = (deadline != USEC_INFINITY).then(|| {
            let t = usec_sub_unsigned(deadline, now(libc::CLOCK_MONOTONIC));
            TimeSpec::new((t / 1_000_000) as i64, (t % 1_000_000 * 1000) as i64)
        });
        match ppoll(&mut fds, timeout, None) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
        let revents: Vec<i16> = fds
            .iter()
            .map(|fd| fd.revents().map_or(0, |r| r.bits()))
            .collect();
        for ((_, link), revents) in links.iter_mut().zip(revents) {
            link.handle_revents(revents);
        }
    }
    Ok(n)
}
