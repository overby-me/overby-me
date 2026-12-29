//! Servers: sockets to listen on, connections, methods, and interfaces.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr, VaList, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::ptr;

use sd_basic::Errno;
use sd_basic::errno::{errno_is_accept_again, errno_of};
use sd_basic::fd_util::{borrow_fd, fd_cloexec, fd_nonblock, rearrange_stdio, safe_close};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds_with_names};
use sd_basic::socket_address::{getpeercred, getsockopt_int};
use sd_basic::user_util::uid_is_valid;

use super::connect::{getenv, mark_varlink_socket, sockaddr_un, unix_socket};
use super::properties::varlink_attach_event;
use super::service::interfaces;
use super::stream::Stream;
use super::{
    EBUSY, Link, State, event_result, sd_varlink, sd_varlink_close, sd_varlink_method_t,
    sd_varlink_ref, sd_varlink_unref, set_c_string,
};
use crate::ffi::{assert_return, neg, put, ref_unref};
use crate::sd_event::{
    SD_EVENT_SIGNAL_PROCMASK, sd_event, sd_event_add_io, sd_event_add_signal, sd_event_default,
    sd_event_exit, sd_event_loop, sd_event_new, sd_event_ref, sd_event_source,
    sd_event_source_disable_unref, sd_event_source_set_priority, sd_event_unref,
};
use crate::sd_json::{CResult, EINVAL, Ptr, code};
use crate::sd_varlink_idl::{ERROR, METHOD, sd_varlink_interface, sd_varlink_symbol, symbols_of};

const CONNECTIONS_MAX: c_uint = 4096;
const CONNECTIONS_PER_UID_MAX: c_uint = 128;

const EPERM: c_int = -libc::EPERM;
const EEXIST: c_int = -libc::EEXIST;

pub type sd_varlink_server_flags_t = i64;

const ROOT_ONLY: i64 = 1 << 0;
const MYSELF_ONLY: i64 = 1 << 1;
const ACCOUNT_UID: i64 = 1 << 2;
const INHERIT_USERDATA: i64 = 1 << 3;
const INPUT_SENSITIVE: i64 = 1 << 4;
const ALLOW_FD_PASSING_INPUT: i64 = 1 << 5;
const ALLOW_FD_PASSING_OUTPUT: i64 = 1 << 6;
const FD_PASSING_INPUT_STRICT: i64 = 1 << 7;
const HANDLE_SIGINT: i64 = 1 << 8;
const HANDLE_SIGTERM: i64 = 1 << 9;
const UPGRADABLE: i64 = 1 << 10;
const ALL_FLAGS: i64 = (1 << 11) - 1;

/// Of the mode of a socket: create the directories that lead to it.
const MODE_MKDIR_0755: libc::mode_t = 1 << 30;

pub type sd_varlink_invocation_flags_t = i64;

const ALLOW_LISTEN: i64 = 1 << 0;
const ALLOW_ACCEPT: i64 = 1 << 1;

pub(super) type Method = unsafe extern "C" fn(*mut sd_varlink, Ptr, i64, *mut c_void) -> c_int;

pub type sd_varlink_connect_t = Option<
    unsafe extern "C" fn(
        server: *mut sd_varlink_server,
        link: *mut sd_varlink,
        userdata: *mut c_void,
    ) -> c_int,
>;
pub type sd_varlink_disconnect_t = Option<
    unsafe extern "C" fn(
        server: *mut sd_varlink_server,
        link: *mut sd_varlink,
        userdata: *mut c_void,
    ),
>;

struct Socket {
    server: *mut sd_varlink_server,
    fd: c_int,
    event_source: *mut sd_event_source,
}

pub struct sd_varlink_server {
    n_ref: u32,
    flags: sd_varlink_server_flags_t,
    /// The newest is the last one.
    sockets: Vec<*mut Socket>,

    methods: BTreeMap<CString, Method>,
    interfaces: BTreeMap<CString, *const sd_varlink_interface>,
    /// Methods and errors, with the name of the interface
    symbols: BTreeMap<CString, *const sd_varlink_symbol>,

    connect_callback: sd_varlink_connect_t,
    disconnect_callback: sd_varlink_disconnect_t,

    event: *mut sd_event,
    event_priority: i64,

    by_uid: BTreeMap<libc::uid_t, c_uint>,
    n_connections: c_uint,
    connections_max: c_uint,
    connections_per_uid_max: c_uint,

    exit_on_idle: bool,
    userdata: *mut c_void,
    description: Option<CString>,
    /// Vendor, product, version, URL
    pub(super) info: [Option<CString>; 4],
}

ref_unref!(
    sd_varlink_server,
    sd_varlink_server_ref,
    sd_varlink_server_unref
);

impl Drop for sd_varlink_server {
    fn drop(&mut self) {
        // SAFETY: nobody else has a reference anymore.
        unsafe {
            close_sockets(self);
            sd_event_unref(self.event);
        }
    }
}

impl sd_varlink_server {
    const fn has(&self, flag: i64) -> bool {
        self.flags & flag != 0
    }

    pub(super) const fn is_upgradable(&self) -> bool {
        self.has(UPGRADABLE)
    }

    pub(super) const fn is_fd_passing_strict(&self) -> bool {
        self.has(FD_PASSING_INPUT_STRICT)
    }

    pub(super) fn method(&self, name: &CStr) -> Option<Method> {
        self.methods.get(name).copied()
    }

    pub(super) fn symbol(&self, name: &CStr) -> Option<*const sd_varlink_symbol> {
        self.symbols.get(name).copied()
    }

    pub(super) fn interface(&self, name: &CStr) -> Option<*const sd_varlink_interface> {
        self.interfaces.get(name).copied()
    }

    /// Sorted
    pub(super) fn interface_names(&self) -> impl Iterator<Item = &CString> {
        self.interfaces.keys()
    }

    /// Everybody may see that this is a socket of Varlink, but connecting takes the right to write.
    const fn listen_mode(&self) -> libc::mode_t {
        if self.has(ROOT_ONLY | MYSELF_ONLY) {
            0o644
        } else {
            0o666
        }
    }

    /// Whether this client may connect, and is not one too many.
    fn accepts(&self, ucred: &libc::ucred) -> bool {
        if self.has(ROOT_ONLY | MYSELF_ONLY) {
            // SAFETY: always succeeds.
            let me = unsafe { libc::getuid() };
            let allowed = (self.has(ROOT_ONLY) && ucred.uid == 0)
                || (self.has(MYSELF_ONLY) && ucred.uid == me);
            if !allowed {
                return false;
            }
        }
        if self.n_connections >= self.connections_max {
            return false;
        }
        let connections = self.by_uid.get(&ucred.uid).copied().unwrap_or(0);
        !self.has(ACCOUNT_UID)
            || (uid_is_valid(ucred.uid) && connections < self.connections_per_uid_max)
    }
}

/// Sets a callback, or removes it. Another one is not replaced.
pub(super) unsafe fn bind<F: Copy>(
    place: *mut Option<F>,
    callback: Option<F>,
    address: fn(F) -> usize,
) -> c_int {
    if let (Some(old), Some(new)) = (*place, callback)
        && address(old) != address(new)
    {
        return EBUSY;
    }
    *place = callback;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_new(
    ret: *mut *mut sd_varlink_server,
    flags: sd_varlink_server_flags_t,
) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    assert_return!(flags & !ALL_FLAGS == 0, EINVAL);
    let server = Box::into_raw(Box::new(sd_varlink_server {
        n_ref: 1,
        flags,
        sockets: Vec::new(),
        methods: BTreeMap::new(),
        interfaces: BTreeMap::new(),
        symbols: BTreeMap::new(),
        connect_callback: None,
        disconnect_callback: None,
        event: ptr::null_mut(),
        event_priority: 0,
        by_uid: BTreeMap::new(),
        n_connections: 0,
        connections_max: sd_varlink_server_connections_max(ptr::null_mut()),
        connections_per_uid_max: sd_varlink_server_connections_per_uid_max(ptr::null_mut()),
        exit_on_idle: false,
        userdata: ptr::null_mut(),
        description: None,
        info: [const { None }; 4],
    }));
    for interface in interfaces() {
        let r = sd_varlink_server_add_interface(server, interface);
        if r < 0 {
            sd_varlink_server_unref(server);
            return r;
        }
    }
    ret.write(server);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_set_info(
    s: *mut sd_varlink_server,
    vendor: *const c_char,
    product: *const c_char,
    version: *const c_char,
    url: *const c_char,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    let info = [vendor, product, version, url]
        .map(|s| (!s.is_null()).then(|| CStr::from_ptr(s).to_owned()));
    (*s).info = info;
    0
}

unsafe fn varlink_server_test_exit_on_idle(s: *mut sd_varlink_server) {
    if (*s).exit_on_idle && !(*s).event.is_null() && (*s).n_connections == 0 {
        sd_event_exit((*s).event, 0);
    }
}

/// `connected` is false for a connection that never came about: then nobody was told of it.
pub(super) unsafe fn varlink_detach_server(v: *mut sd_varlink, connected: bool) {
    let s = (*v).server;
    if s.is_null() {
        return;
    }
    if let Some(ucred) = (*v).stream.known_peer_ucred()
        && let Some(connections) = (*s).by_uid.get_mut(&ucred.uid)
    {
        *connections -= 1;
        if *connections == 0 {
            (*s).by_uid.remove(&ucred.uid);
        }
    }
    assert!((*s).n_connections > 0, "a connection that was not counted");
    (*s).n_connections -= 1;
    (*v).server = ptr::null_mut();
    if let Some(callback) = (*s).disconnect_callback.filter(|_| connected) {
        callback(s, v, (*s).userdata);
    }
    varlink_server_test_exit_on_idle(s);
    // Each had a reference to the other.
    sd_varlink_server_unref(s);
    sd_varlink_unref(v);
}

/// The connection belongs to the server. What is returned is borrowed.
unsafe fn add_connection(
    s: *mut sd_varlink_server,
    input_fd: c_int,
    output_fd: c_int,
    override_ucred: *const libc::ucred,
) -> CResult<*mut sd_varlink> {
    let ucred = if (*s).has(ROOT_ONLY | MYSELF_ONLY | ACCOUNT_UID) {
        let ucred = if let Some(ucred) = override_ucred.as_ref() {
            *ucred
        } else if input_fd == output_fd {
            getpeercred(borrow_fd(input_fd)).map_err(neg)?
        } else {
            return Err(-libc::EOPNOTSUPP);
        };
        if !(*s).accepts(&ucred) {
            return Err(EPERM);
        }
        Some(ucred)
    } else {
        None
    };

    let link = Link::new();
    let v = link.0;
    (*s).n_connections += 1;
    if let Some(ucred) = ucred {
        if (*s).has(ACCOUNT_UID) {
            *(*s).by_uid.entry(ucred.uid).or_insert(0) += 1;
        }
        (*v).stream.set_peer_ucred(ucred);
    }
    // Until the connection is closed each has a reference to the other.
    (*v).server = sd_varlink_server_ref(s);
    sd_varlink_ref(v);

    if let Err(e) = (*v).stream.attach_fds(input_fd, output_fd) {
        sd_varlink_close(v);
        return Err(e);
    }
    if (*s).has(INHERIT_USERDATA) {
        (*v).userdata = (*s).userdata;
    }
    (*v).stream.bounded_reads = (*s).is_upgradable();
    let mut description = (*s)
        .description
        .as_deref()
        .unwrap_or(c"varlink")
        .to_bytes()
        .to_vec();
    description.extend_from_slice(format!("-{input_fd}-{output_fd}").as_bytes());
    (*v).stream.description = CString::new(description).ok();

    let strict = (*s).is_fd_passing_strict();
    let _ = (*v)
        .stream
        .set_allow_fd_passing_input((*s).has(ALLOW_FD_PASSING_INPUT), strict);
    let _ = (*v)
        .stream
        .set_allow_fd_passing_output((*s).has(ALLOW_FD_PASSING_OUTPUT));

    if !(*s).event.is_null()
        && let Err(e) = varlink_attach_event(v, (*s).event, (*s).event_priority)
    {
        // The caller still has the descriptors if this fails.
        (*v).stream.input_fd = -libc::EBADF;
        (*v).stream.output_fd = -libc::EBADF;
        sd_varlink_close(v);
        return Err(e);
    }
    (*v).state = State::IdleServer;
    mark_varlink_socket(input_fd, c"server");
    Ok(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_add_connection_pair(
    s: *mut sd_varlink_server,
    input_fd: c_int,
    output_fd: c_int,
    override_ucred: *const libc::ucred,
    ret: *mut *mut sd_varlink,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(input_fd >= 0, -libc::EBADF);
    assert_return!(output_fd >= 0, -libc::EBADF);
    code(
        add_connection(s, input_fd, output_fd, override_ucred).map(|v| {
            put(ret, v);
            0
        }),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_add_connection(
    s: *mut sd_varlink_server,
    fd: c_int,
    ret: *mut *mut sd_varlink,
) -> c_int {
    sd_varlink_server_add_connection_pair(s, fd, fd, ptr::null(), ret)
}

unsafe extern "C" fn connect_callback(
    _source: *mut sd_event_source,
    fd: c_int,
    _revents: u32,
    userdata: *mut c_void,
) -> c_int {
    let s = (*userdata.cast::<Socket>()).server;
    let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    let accepted = libc::accept4(fd, ptr::null_mut(), ptr::null_mut(), flags);
    let fd = match Errno::result(accepted) {
        Ok(fd) => fd,
        Err(e) if errno_is_accept_again(e) => return 0,
        Err(e) => return neg(e),
    };
    let Ok(v) = add_connection(s, fd, fd, ptr::null()) else {
        safe_close(fd);
        return 0;
    };
    if (*s).has(INPUT_SENSITIVE) {
        (*v).stream.input_sensitive = true;
    }
    if let Some(callback) = (*s).connect_callback {
        // The callback may close the connection, or shut the server down.
        let link = Link::new_ref(v);
        if callback(s, v, (*s).userdata) < 0 {
            sd_varlink_close(link.0);
        }
    }
    0
}

unsafe fn add_event_source(s: *mut sd_varlink_server, socket: *mut Socket) -> CResult {
    let mut source = ptr::null_mut();
    event_result(sd_event_add_io(
        (*s).event,
        &raw mut source,
        (*socket).fd,
        libc::EPOLLIN as u32,
        Some(connect_callback),
        socket.cast(),
    ))?;
    if let Err(e) = event_result(sd_event_source_set_priority(source, (*s).event_priority)) {
        sd_event_source_disable_unref(source);
        return Err(e);
    }
    (*socket).event_source = source;
    Ok(())
}

/// Takes the descriptor, if it does not fail.
unsafe fn add_socket(s: *mut sd_varlink_server, fd: c_int) -> CResult {
    let socket = Box::into_raw(Box::new(Socket {
        server: s,
        fd,
        event_source: ptr::null_mut(),
    }));
    if !(*s).event.is_null()
        && let Err(e) = add_event_source(s, socket)
    {
        drop(Box::from_raw(socket));
        return Err(e);
    }
    (*s).sockets.push(socket);
    Ok(())
}

unsafe fn close_sockets(s: *mut sd_varlink_server) {
    while let Some(socket) = (*s).sockets.pop() {
        let socket = Box::from_raw(socket);
        sd_event_source_disable_unref(socket.event_source);
        safe_close(socket.fd);
    }
}

unsafe fn listen_fd(s: *mut sd_varlink_server, fd: c_int) -> CResult {
    fd_nonblock(borrow_fd(fd), true).map_err(neg)?;
    fd_cloexec(borrow_fd(fd), true).map_err(neg)?;
    if (*s).is_fd_passing_strict() {
        Stream::setsockopt_passrights(fd, (*s).has(ALLOW_FD_PASSING_INPUT));
    }
    add_socket(s, fd)?;
    mark_varlink_socket(fd, c"listen");
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_listen_fd(
    s: *mut sd_varlink_server,
    fd: c_int,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(fd >= 0, -libc::EBADF);
    code(listen_fd(s, fd).map(|()| 0))
}

fn create_directories_to(path: &CStr) -> CResult {
    if let Ok(path) = path.to_str() {
        return mkdir_parents(path, 0o755).map_err(neg);
    }
    let path = std::path::Path::new(OsStr::from_bytes(path.to_bytes()));
    path.parent().map_or(Ok(()), |parent| {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(parent)
            .map_err(|e| neg(errno_of(&e)))
    })
}

unsafe fn listen_address(s: *mut sd_varlink_server, address: &CStr, mode: libc::mode_t) -> CResult {
    let mode = if mode == libc::mode_t::MAX {
        (*s).listen_mode()
    } else {
        mode
    };
    assert_return!(mode & !(0o777 | MODE_MKDIR_0755) == 0, Err(EINVAL));
    let is_path = address.to_bytes().starts_with(b"/");
    if mode & MODE_MKDIR_0755 != 0 && is_path {
        create_directories_to(address)?;
    }
    let (sa, size) = sockaddr_un(address)?;
    let fd = unix_socket()?;
    mark_varlink_socket(fd.as_raw_fd(), c"listen");
    if (*s).is_fd_passing_strict() {
        Stream::setsockopt_passrights(fd.as_raw_fd(), (*s).has(ALLOW_FD_PASSING_INPUT));
    }
    if is_path {
        libc::unlink(address.as_ptr());
    }
    let umask = libc::umask(!mode & 0o777);
    let bound = Errno::result(libc::bind(fd.as_raw_fd(), (&raw const sa).cast(), size));
    libc::umask(umask);
    bound.map_err(neg)?;
    if is_path {
        mark_entrypoint(address);
    }
    // As many as the kernel allows
    Errno::result(libc::listen(fd.as_raw_fd(), c_int::MAX)).map_err(neg)?;
    add_socket(s, fd.as_raw_fd())?;
    let _ = fd.into_raw_fd();
    Ok(())
}

/// Like [`mark_varlink_socket`], for the inode that others connect to.
unsafe fn mark_entrypoint(path: &CStr) {
    if sd_basic::socket_util::socket_xattr_supported() == Ok(true) {
        let role = c"entrypoint";
        libc::setxattr(
            path.as_ptr(),
            c"user.varlink".as_ptr(),
            role.as_ptr().cast(),
            role.count_bytes(),
            0,
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_listen_address(
    s: *mut sd_varlink_server,
    address: *const c_char,
    mode: libc::mode_t,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(!address.is_null(), EINVAL);
    code(listen_address(s, CStr::from_ptr(address), mode).map(|()| 0))
}

/// Two pipes tell whose they are, but not which process that is.
unsafe fn ucred_of_pipes(input_fd: c_int, output_fd: c_int) -> CResult<Option<libc::ucred>> {
    let stat = |fd| {
        let mut st: libc::stat = std::mem::zeroed();
        Errno::result(libc::fstat(fd, &raw mut st))
            .map(|_| st)
            .map_err(neg)
    };
    let (a, b) = (stat(input_fd)?, stat(output_fd)?);
    let is_pipe = |st: &libc::stat| st.st_mode & libc::S_IFMT == libc::S_IFIFO;
    let same_owner = (a.st_uid, a.st_gid) == (b.st_uid, b.st_gid);
    Ok(
        (is_pipe(&a) && is_pipe(&b) && same_owner).then_some(libc::ucred {
            pid: 0,
            uid: a.st_uid,
            gid: a.st_gid,
        }),
    )
}

unsafe fn add_connection_stdio(s: *mut sd_varlink_server) -> CResult<*mut sd_varlink> {
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    let dup = |fd| {
        Errno::result(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3))
            .map(|fd| OwnedFd::from_raw_fd(fd))
            .map_err(neg)
    };
    let (input, output) = (dup(libc::STDIN_FILENO)?, dup(libc::STDOUT_FILENO)?);
    // Whatever else the program prints must not go there.
    rearrange_stdio(-1, -1, libc::STDERR_FILENO).map_err(neg)?;
    fd_nonblock(input.as_fd(), true).map_err(neg)?;
    fd_nonblock(output.as_fd(), true).map_err(neg)?;
    let ucred = ucred_of_pipes(input.as_raw_fd(), output.as_raw_fd())?;
    let ucred = ucred.as_ref().map_or(ptr::null(), ptr::from_ref);
    let v = add_connection(s, input.as_raw_fd(), output.as_raw_fd(), ucred)?;
    let _ = (input.into_raw_fd(), output.into_raw_fd());
    Ok(v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_add_connection_stdio(
    s: *mut sd_varlink_server,
    ret: *mut *mut sd_varlink,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    code(add_connection_stdio(s).map(|v| {
        put(ret, v);
        0
    }))
}

fn is_listening(fd: c_int) -> CResult<bool> {
    // SAFETY: only used for this call.
    let fd = unsafe { borrow_fd(fd) };
    getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_ACCEPTCONN)
        .map(|b| b != 0)
        .map_err(neg)
}

/// Adds the descriptors with this name that the program was started with. Returns how many.
unsafe fn listen_name(s: *mut sd_varlink_server, name: &[u8]) -> CResult<c_int> {
    let names = sd_listen_fds_with_names(false).map_err(neg)?;
    let mut n = 0;
    for (fd, fd_name) in (SD_LISTEN_FDS_START..).zip(names) {
        if fd_name.as_bytes() != name {
            continue;
        }
        if is_listening(fd)? {
            listen_fd(s, fd)?;
        } else {
            add_connection(s, fd, fd, ptr::null())?;
        }
        n += 1;
    }
    Ok(n)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_listen_name(
    s: *mut sd_varlink_server,
    name: *const c_char,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(!name.is_null(), EINVAL);
    code(listen_name(s, CStr::from_ptr(name).to_bytes()))
}

const LISTEN: &CStr = c"SYSTEMD_VARLINK_LISTEN";

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_listen_auto(s: *mut sd_varlink_server) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    let n = code(listen_name(s, b"varlink"));
    if n < 0 {
        return n;
    }
    let Some(address) = getenv(LISTEN) else {
        return n;
    };
    let r = if address == c"-" {
        add_connection_stdio(s).map(drop)
    } else {
        listen_address(s, address, (*s).listen_mode())
    };
    code(r.map(|()| n + 1))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_set_userdata(
    s: *mut sd_varlink_server,
    userdata: *mut c_void,
) -> *mut c_void {
    assert_return!(!s.is_null(), ptr::null_mut());
    std::mem::replace(&mut (*s).userdata, userdata)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_get_userdata(s: *mut sd_varlink_server) -> *mut c_void {
    assert_return!(!s.is_null(), ptr::null_mut());
    (*s).userdata
}

unsafe fn loop_auto(s: *mut sd_varlink_server, event: *mut sd_event) -> c_int {
    sd_varlink_server_set_exit_on_idle(s, 1);
    for (flag, signal) in [
        (HANDLE_SIGINT, libc::SIGINT),
        (HANDLE_SIGTERM, libc::SIGTERM),
    ] {
        if (*s).has(flag) {
            let signal = signal | SD_EVENT_SIGNAL_PROCMASK;
            let r = sd_event_add_signal(event, ptr::null_mut(), signal, None, ptr::null_mut());
            if r < 0 {
                return r;
            }
        }
    }
    let mut r = sd_varlink_server_attach_event(s, event, 0);
    if r >= 0 {
        r = sd_varlink_server_listen_auto(s);
    }
    if r < 0 {
        return r;
    }
    sd_event_loop(event)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_loop_auto(s: *mut sd_varlink_server) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!((*s).event.is_null(), EBUSY);
    let mut event = ptr::null_mut();
    let r = sd_event_new(&raw mut event);
    if r < 0 {
        return r;
    }
    let r = loop_auto(s, event);
    sd_event_unref(event);
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_shutdown(s: *mut sd_varlink_server) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    close_sockets(s);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_set_exit_on_idle(
    s: *mut sd_varlink_server,
    b: c_int,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    (*s).exit_on_idle = b != 0;
    varlink_server_test_exit_on_idle(s);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_attach_event(
    s: *mut sd_varlink_server,
    e: *mut sd_event,
    priority: i64,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!((*s).event.is_null(), EBUSY);
    if e.is_null() {
        let r = sd_event_default(&raw mut (*s).event);
        if r < 0 {
            return r;
        }
    } else {
        (*s).event = sd_event_ref(e);
    }
    (*s).event_priority = priority;
    for i in (0..(*s).sockets.len()).rev() {
        if let Err(e) = add_event_source(s, (&(*s).sockets)[i]) {
            sd_varlink_server_detach_event(s);
            return e;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_detach_event(s: *mut sd_varlink_server) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    for i in (0..(*s).sockets.len()).rev() {
        let socket = (&(*s).sockets)[i];
        super::disable_unref(&raw mut (*socket).event_source);
    }
    let event = std::mem::replace(&mut (*s).event, ptr::null_mut());
    sd_event_unref(event);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_get_event(s: *mut sd_varlink_server) -> *mut sd_event {
    assert_return!(!s.is_null(), ptr::null_mut());
    (*s).event
}

/// Whether what is left of the name after that of the interface is one word.
fn symbol_in_interface(name: &CStr, interface: &[u8]) -> bool {
    name.to_bytes()
        .strip_prefix(interface)
        .and_then(|rest| rest.strip_prefix(b"."))
        .is_some_and(|rest| !rest.contains(&b'.'))
}

unsafe fn bind_method(s: *mut sd_varlink_server, method: &CStr, callback: Method) -> c_int {
    if symbol_in_interface(method, b"org.varlink.service")
        || symbol_in_interface(method, b"io.systemd")
    {
        return EEXIST;
    }
    let bound = *(*s).methods.entry(method.to_owned()).or_insert(callback);
    if bound as usize == callback as usize {
        0
    } else {
        EEXIST
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_bind_method(
    s: *mut sd_varlink_server,
    method: *const c_char,
    callback: sd_varlink_method_t,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(!method.is_null(), EINVAL);
    assert_return!(callback.is_some(), EINVAL);
    callback.map_or(EINVAL, |callback| {
        bind_method(s, CStr::from_ptr(method), callback)
    })
}

unsafe fn bind_method_many(s: *mut sd_varlink_server, ap: &mut VaList<'_>) -> c_int {
    loop {
        let method: *const c_char = ap.next_arg();
        if method.is_null() {
            return 0;
        }
        let callback: *const c_void = ap.next_arg();
        let r = match std::mem::transmute::<*const c_void, sd_varlink_method_t>(callback) {
            Some(callback) => bind_method(s, CStr::from_ptr(method), callback),
            None => crate::sd_json::not_reached(),
        };
        if r < 0 {
            return r;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_bind_method_many_internal(
    s: *mut sd_varlink_server,
    mut args: ...
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    bind_method_many(s, &mut args)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_bind_connect(
    s: *mut sd_varlink_server,
    connect: sd_varlink_connect_t,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    bind(&raw mut (*s).connect_callback, connect, |f| f as usize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_bind_disconnect(
    s: *mut sd_varlink_server,
    disconnect: sd_varlink_disconnect_t,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    bind(&raw mut (*s).disconnect_callback, disconnect, |f| {
        f as usize
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_add_interface(
    s: *mut sd_varlink_server,
    interface: *const sd_varlink_interface,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(!interface.is_null(), EINVAL);
    assert_return!(!(*interface).name.is_null(), EINVAL);
    let name = CStr::from_ptr((*interface).name).to_owned();
    if (*s).interfaces.contains_key(&name) {
        return EEXIST;
    }
    let prefix = [name.as_bytes(), b"."].concat();
    (*s).interfaces.insert(name, interface);
    for symbol in symbols_of(interface) {
        // Calls and errors are validated, types only as a part of them.
        if !matches!((**symbol).symbol_type, METHOD | ERROR) {
            continue;
        }
        let name = [&prefix, CStr::from_ptr((**symbol).name).to_bytes()].concat();
        let name = CString::new(name).unwrap_or_default();
        if *(*s).symbols.entry(name).or_insert(*symbol) != *symbol {
            return EEXIST;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_add_interface_many_internal(
    s: *mut sd_varlink_server,
    mut args: ...
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    loop {
        let interface: *const sd_varlink_interface = args.next_arg();
        if interface.is_null() {
            return 0;
        }
        let r = sd_varlink_server_add_interface(s, interface);
        if r < 0 {
            return r;
        }
    }
}

/// The default without a server: three quarters of the descriptors the process can have.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_connections_max(s: *mut sd_varlink_server) -> c_uint {
    if !s.is_null() {
        return (*s).connections_max;
    }
    let size = c_uint::try_from(libc::getdtablesize()).unwrap_or(0);
    CONNECTIONS_MAX.min(size / 4 * 3)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_connections_per_uid_max(
    s: *mut sd_varlink_server,
) -> c_uint {
    if !s.is_null() {
        return (*s).connections_per_uid_max;
    }
    let max = sd_varlink_server_connections_max(ptr::null_mut());
    if CONNECTIONS_PER_UID_MAX > max {
        max / 4 * 3
    } else {
        CONNECTIONS_PER_UID_MAX
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_set_connections_per_uid_max(
    s: *mut sd_varlink_server,
    m: c_uint,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(m > 0, EINVAL);
    (*s).connections_per_uid_max = m;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_set_connections_max(
    s: *mut sd_varlink_server,
    m: c_uint,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    assert_return!(m > 0, EINVAL);
    (*s).connections_max = m;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_current_connections(
    s: *mut sd_varlink_server,
) -> c_uint {
    s.as_ref().map_or(0, |s| s.n_connections)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_varlink_server_set_description(
    s: *mut sd_varlink_server,
    description: *const c_char,
) -> c_int {
    assert_return!(!s.is_null(), EINVAL);
    set_c_string(&raw mut (*s).description, description)
}

fn invocation(flags: sd_varlink_invocation_flags_t) -> CResult<bool> {
    // SAFETY: the name is a C string.
    if unsafe { getenv(LISTEN) }.is_some() {
        return Ok(true);
    }
    let names = sd_listen_fds_with_names(false).map_err(neg)?;
    if names.len() > 1 {
        return Err(-libc::ETOOMANYREFS);
    }
    if names.first().is_none_or(|name| name != "varlink") {
        return Ok(false);
    }
    let allowed = match flags & (ALLOW_LISTEN | ALLOW_ACCEPT) {
        0 => false,
        ALLOW_LISTEN => is_listening(SD_LISTEN_FDS_START)?,
        ALLOW_ACCEPT => !is_listening(SD_LISTEN_FDS_START)?,
        _ => true,
    };
    if allowed {
        Ok(true)
    } else {
        Err(-libc::EISCONN)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_varlink_invocation(flags: sd_varlink_invocation_flags_t) -> c_int {
    code(invocation(flags).map(c_int::from))
}
