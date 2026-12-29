//! New connections of clients.

use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;

use ::sd_varlink::process::{Fds, spawn};
use sd_basic::Errno;
use sd_basic::config::VARLINK_BRIDGES_DIR;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fd_util::{borrow_fd, fd_move_above_stdio, fd_nonblock, format_proc_fd_path};
use sd_basic::path_util::{
    filename_is_valid, path_is_normalized, path_is_valid, path_join, path_simplify,
};
use sd_basic::socket_util::socket_xattr_supported;
use sd_basic::strv::strv_split_full;

use super::{Link, State, sd_varlink};
use crate::ffi::{assert_return, neg};
use crate::sd_json::{CResult, EINVAL, code};

const EPROTONOSUPPORT: c_int = -libc::EPROTONOSUPPORT;

unsafe extern "C" {
    fn secure_getenv(name: *const c_char) -> *mut c_char;
}

/// `None` as well if the program has more privileges than the user who started it.
pub(super) unsafe fn getenv<'a>(name: &CStr) -> Option<&'a CStr> {
    let s = secure_getenv(name.as_ptr());
    (!s.is_null()).then(|| CStr::from_ptr(s))
}

/// Tells tools that this is a socket of Varlink. Not all kernels can.
pub(super) fn mark_varlink_socket(fd: c_int, role: &CStr) {
    if socket_xattr_supported() == Ok(true) {
        // SAFETY: C strings, and the length of the second.
        unsafe {
            libc::fsetxattr(
                fd,
                c"user.varlink".as_ptr(),
                role.as_ptr().cast(),
                role.count_bytes(),
                0,
            )
        };
    }
}

/// `/path` or `@abstract`. The error for paths that are too long is `ENAMETOOLONG`.
pub(super) fn sockaddr_un(path: &CStr) -> CResult<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: zeros are an address.
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let name = path.to_bytes();
    let is_abstract = name.starts_with(b"@");
    if name.len() < 2 || !(is_abstract || name.starts_with(b"/")) {
        return Err(EINVAL);
    }
    if name.len() + 1 > sa.sun_path.len() {
        return Err(if is_abstract {
            EINVAL
        } else {
            -libc::ENAMETOOLONG
        });
    }
    sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in sa.sun_path.iter_mut().zip(name) {
        *to = *from as c_char;
    }
    if is_abstract {
        sa.sun_path[0] = 0;
    }
    // The NUL byte is a part of paths, but not of abstract names.
    let size =
        std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + usize::from(!is_abstract);
    Ok((sa, size as libc::socklen_t))
}

pub(super) fn unix_socket() -> CResult<OwnedFd> {
    let type_ = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: the descriptor is new.
    let fd = unsafe {
        let fd = Errno::result(libc::socket(libc::AF_UNIX, type_, 0)).map_err(neg)?;
        OwnedFd::from_raw_fd(fd)
    };
    Ok(fd_move_above_stdio(fd))
}

fn connect_to(fd: &OwnedFd, address: &CStr) -> CResult {
    let connect = |address: &CStr| {
        let (sa, size) = sockaddr_un(address)?;
        // SAFETY: the address goes with its size.
        let r = unsafe { libc::connect(fd.as_raw_fd(), (&raw const sa).cast(), size) };
        Errno::result(r).map(drop).map_err(neg)
    };
    match connect(address) {
        Err(e) if e == -libc::ENAMETOOLONG => {
            // SAFETY: a C string, and the descriptor is new.
            let inode = unsafe {
                let flags = libc::O_PATH | libc::O_CLOEXEC;
                let fd = Errno::result(libc::open(address.as_ptr(), flags)).map_err(neg)?;
                OwnedFd::from_raw_fd(fd)
            };
            let link = CString::new(format_proc_fd_path(inode.as_fd())).unwrap_or_default();
            connect(&link)
        }
        r => r,
    }
}

unsafe fn put_link(ret: *mut *mut sd_varlink, link: CResult<Link>) -> c_int {
    code(link.map(|link| {
        (*link.0).state = State::IdleClient;
        ret.write(link.into_raw());
        0
    }))
}

unsafe fn connect_address(address: &CStr) -> CResult<Link> {
    let link = Link::new();
    let fd = unix_socket()?;
    if let Err(e) = connect_to(&fd, address) {
        if e != -libc::EAGAIN && e != -libc::EINPROGRESS {
            return Err(e);
        }
        (*link.0).stream.set_connecting();
    }
    (*link.0)
        .stream
        .attach_fds(fd.as_raw_fd(), fd.as_raw_fd())?;
    mark_varlink_socket(fd.into_raw_fd(), c"client");
    Ok(link)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_connect_address(
    ret: *mut *mut sd_varlink,
    address: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    assert_return!(!address.is_null(), EINVAL);
    put_link(ret, connect_address(CStr::from_ptr(address)))
}

fn socketpair() -> CResult<(OwnedFd, OwnedFd)> {
    let type_ = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let mut fds = [0; 2];
    // SAFETY: room for two descriptors, which are new.
    let (client, server) = unsafe {
        Errno::result(libc::socketpair(libc::AF_UNIX, type_, 0, fds.as_mut_ptr())).map_err(neg)?;
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    mark_varlink_socket(client.as_raw_fd(), c"client");
    mark_varlink_socket(server.as_raw_fd(), c"server");
    // The other program does not expect to be told to come back later.
    fd_nonblock(server.as_fd(), false).map_err(neg)?;
    Ok((client, server))
}

unsafe fn connect_child<S: AsRef<[u8]>>(
    command: &[u8],
    argv: &[S],
    fds: impl FnOnce(&OwnedFd) -> Fds<'_>,
) -> CResult<Link> {
    let (client, server) = socketpair()?;
    let child = spawn(command, argv, fds(&server)).map_err(neg)?;
    let link = Link::new();
    (*link.0)
        .stream
        .attach_fds(client.as_raw_fd(), client.as_raw_fd())?;
    let _ = client.into_raw_fd();
    (*link.0).exec = Some(child);
    Ok(link)
}

unsafe fn connect_exec<S: AsRef<[u8]>>(command: &[u8], argv: &[S]) -> CResult<Link> {
    if argv.is_empty() {
        return connect_child(command, &[command], |fd| Fds::Listen(fd));
    }
    connect_child(command, argv, |fd| Fds::Listen(fd))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_connect_exec(
    ret: *mut *mut sd_varlink,
    command: *const c_char,
    argv: *mut *mut c_char,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    assert_return!(!command.is_null(), EINVAL);
    let mut arguments = Vec::new();
    if !argv.is_null() {
        let mut i = argv;
        while !(*i).is_null() {
            arguments.push(CStr::from_ptr(*i).to_bytes());
            i = i.add(1);
        }
    }
    let command = CStr::from_ptr(command).to_bytes();
    put_link(ret, connect_exec(command, &arguments))
}

fn ssh_path() -> CResult<String> {
    // SAFETY: the name is a C string.
    let ssh = unsafe { getenv(c"SYSTEMD_SSH") }.unwrap_or(c"ssh");
    let ssh = ssh.to_str().map_err(|_e| EINVAL)?;
    if !path_is_valid(ssh) {
        return Err(EINVAL);
    }
    Ok(ssh.to_owned())
}

/// `None` if it is not absolute, or leaves the directory that it seems to be in.
fn normalized_path(p: &str) -> CResult<String> {
    if !p.starts_with('/') {
        return Err(EINVAL);
    }
    let p = path_simplify(p);
    if path_is_normalized(&p) {
        Ok(p)
    } else {
        Err(EINVAL)
    }
}

/// `HOST:PATH`, a socket there
unsafe fn connect_ssh_unix(specification: &str) -> CResult<Link> {
    let ssh = ssh_path()?;
    let (host, path) = specification.split_once(':').ok_or(EINVAL)?;
    let path = normalized_path(path)?;
    connect_child(ssh.as_bytes(), &["ssh", "-W", &path, host], |fd| {
        Fds::Stdio(fd, fd)
    })
}

/// `HOST:COMMAND`, the standard input and output of a command there
unsafe fn connect_ssh_exec(specification: &str) -> CResult<Link> {
    let ssh = ssh_path()?;
    let (host, command) = specification.split_once(':').ok_or(EINVAL)?;
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE;
    let command = strv_split_full(command, None, flags).map_err(neg)?;
    if command.is_empty() {
        return Err(EINVAL);
    }
    let mut argv = vec![
        "ssh",
        "-e",
        "none",
        "-T",
        host,
        "env",
        "SYSTEMD_VARLINK_LISTEN=-",
    ];
    argv.extend(command.iter().map(String::as_str));

    let pipe = || nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(neg);
    let (stdin, input) = pipe()?;
    let (output, stdout) = pipe()?;
    let child = spawn(ssh.as_str(), &argv, Fds::Stdio(&stdin, &stdout)).map_err(neg)?;
    fd_nonblock(input.as_fd(), true).map_err(neg)?;
    fd_nonblock(output.as_fd(), true).map_err(neg)?;
    let link = Link::new();
    (*link.0)
        .stream
        .attach_fds(output.as_raw_fd(), input.as_raw_fd())?;
    let _ = (output.into_raw_fd(), input.into_raw_fd());
    (*link.0).exec = Some(child);
    Ok(link)
}

fn is_valid_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'+' | b'.' | b'-'))
        && filename_is_valid(s)
}

/// A program for the scheme, which is told the URL
unsafe fn connect_bridge(url: &[u8]) -> CResult<Link> {
    let colon = url.iter().position(|c| *c == b':').ok_or(EPROTONOSUPPORT)?;
    let scheme = std::str::from_utf8(&url[..colon])
        .ok()
        .filter(|s| is_valid_scheme(s))
        .ok_or(EPROTONOSUPPORT)?;
    let directory = getenv(c"SYSTEMD_VARLINK_BRIDGES_DIR")
        .map_or(VARLINK_BRIDGES_DIR.into(), CStr::to_string_lossy);
    let bridge = path_join(&[&directory, scheme]);
    let path = CString::new(bridge.as_str()).map_err(|_e| EINVAL)?;
    if libc::access(path.as_ptr(), libc::X_OK) < 0 {
        return Err(match Errno::last() {
            Errno::ENOENT => EPROTONOSUPPORT,
            e => neg(e),
        });
    }
    connect_exec(bridge.as_bytes(), &[bridge.as_bytes(), url])
}

unsafe fn connect_url(url: &CStr) -> CResult<Link> {
    enum Scheme {
        Unix,
        Exec,
        SshUnix,
        SshExec,
    }
    let url = url.to_bytes();
    let built_in: [(&[u8], Scheme); 5] = [
        (b"unix:", Scheme::Unix),
        (b"exec:", Scheme::Exec),
        (b"ssh:", Scheme::SshUnix),
        (b"ssh-unix:", Scheme::SshUnix),
        (b"ssh-exec:", Scheme::SshExec),
    ];
    let Some((p, scheme)) = built_in
        .into_iter()
        .find_map(|(prefix, scheme)| Some((url.strip_prefix(prefix)?, scheme)))
    else {
        return connect_bridge(url);
    };
    if p.iter().any(|c| matches!(c, b';' | b'?' | b'#')) {
        return Err(EPROTONOSUPPORT);
    }
    // One character for each byte, and back: a path need not be text.
    let characters: String = p.iter().map(|b| char::from(*b)).collect();
    let bytes = |s: &str| s.chars().map(|c| c as u8).collect::<Vec<u8>>();
    let p = match scheme {
        Scheme::SshUnix | Scheme::SshExec => {
            let p = std::str::from_utf8(p).map_err(|_e| EINVAL)?;
            return if matches!(scheme, Scheme::SshUnix) {
                connect_ssh_unix(p)
            } else {
                connect_ssh_exec(p)
            };
        }
        // A name in the abstract namespace
        Scheme::Unix if p.starts_with(b"@") => p.to_vec(),
        Scheme::Unix | Scheme::Exec => bytes(&normalized_path(&characters)?),
    };
    if matches!(scheme, Scheme::Exec) {
        return connect_exec(&p, &[] as &[&[u8]]);
    }
    connect_address(&CString::new(p).map_err(|_e| EINVAL)?)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_connect_url(
    ret: *mut *mut sd_varlink,
    url: *const c_char,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    assert_return!(!url.is_null(), EINVAL);
    put_link(ret, connect_url(CStr::from_ptr(url)))
}

unsafe fn connect_fd_pair(
    input_fd: c_int,
    output_fd: c_int,
    override_ucred: *const libc::ucred,
) -> CResult<Link> {
    let link = Link::new();
    fd_nonblock(borrow_fd(input_fd), true).map_err(neg)?;
    if output_fd != input_fd {
        fd_nonblock(borrow_fd(output_fd), true).map_err(neg)?;
    }
    (*link.0).stream.attach_fds(input_fd, output_fd)?;
    mark_varlink_socket(input_fd, c"client");
    if let Some(ucred) = override_ucred.as_ref() {
        (*link.0).stream.set_peer_ucred(*ucred);
    }
    Ok(link)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_connect_fd_pair(
    ret: *mut *mut sd_varlink,
    input_fd: c_int,
    output_fd: c_int,
    override_ucred: *const libc::ucred,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    assert_return!(input_fd >= 0, -libc::EBADF);
    assert_return!(output_fd >= 0, -libc::EBADF);
    put_link(ret, connect_fd_pair(input_fd, output_fd, override_ucred))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_connect_fd(ret: *mut *mut sd_varlink, fd: c_int) -> c_int {
    sd_varlink_connect_fd_pair(ret, fd, fd, ptr::null())
}
