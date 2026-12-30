//! Addresses of buses, from `sd-bus.c`, and `bus-container.c`: how a connection begins.

use std::ffi::{c_char, c_int};
use std::ptr;

use ::sd_bus::bus_container::container_get_leader;
use sd_basic::hexdecoct::unhexchar;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::namespace_util::{
    NamespaceSelection, are_our_namespaces, namespace_enter, namespace_open,
};
use sd_basic::parse_util::parse_pid;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::user_util::{parse_gid, parse_uid};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

use super::bus::*;
use super::event::{bus_attach_inotify_event, bus_attach_io_events};
use super::socket::*;
use super::types::*;
use super::util::*;
use crate::ffi::neg;

/// One address of a list, without its transport.
struct Parser<'a> {
    rest: &'a [u8],
}

impl Parser<'_> {
    fn at_end(&self) -> bool {
        matches!(self.rest.first(), None | Some(b';'))
    }

    /// The value at the begin, up to the next comma, unescaped.
    fn value(&mut self) -> Result<Vec<u8>> {
        let l = self
            .rest
            .iter()
            .position(|c| matches!(c, b',' | b';'))
            .unwrap_or(self.rest.len());
        let (escaped, rest) = self.rest.split_at(l);
        let mut value = Vec::with_capacity(l);
        let mut bytes = escaped.iter().copied();
        while let Some(c) = bytes.next() {
            value.push(if c == b'%' {
                let mut hex = || bytes.next().and_then(unhexchar).ok_or(Errno::EINVAL);
                hex()? << 4 | hex()?
            } else {
                c
            });
        }
        // It becomes a C string.
        if let Some(l) = value.iter().position(|c| *c == 0) {
            value.truncate(l);
        }
        self.rest = rest.strip_prefix(b",").unwrap_or(rest);
        Ok(value)
    }

    /// Takes the value if this is its key, which may only be there once.
    fn key(&mut self, key: &str, value: &mut Option<Vec<u8>>) -> Result<bool> {
        let rest = self.rest.strip_prefix(key.as_bytes());
        let Some(rest) = rest.and_then(|rest| rest.strip_prefix(b"=")) else {
            return Ok(false);
        };
        if value.is_some() {
            return Err(Errno::EINVAL);
        }
        self.rest = rest;
        *value = Some(self.value()?);
        Ok(true)
    }

    fn skip(&mut self) {
        // Even past a semicolon, as in C.
        let l = self.rest.iter().position(|c| *c == b',');
        self.rest = l.map_or(&[], |l| &self.rest[l + 1..]);
    }

    /// Takes all keys that are known, and skips the others.
    fn keys(&mut self, known: &mut [(&str, &mut Option<Vec<u8>>)]) -> Result {
        'next: while !self.at_end() {
            for (key, value) in &mut *known {
                if self.key(key, value)? {
                    continue 'next;
                }
            }
            self.skip();
        }
        Ok(())
    }
}

fn number(value: &[u8]) -> Result<&str> {
    str::from_utf8(value).ok().ok_or(Errno::EINVAL)
}

/// `name` is as it should be in the address, and with a NUL byte after it even if it needs none.
unsafe fn set_sockaddr_un(b: *mut sd_bus, name: &[u8], size: usize) -> Result {
    let mut un: libc::sockaddr_un = std::mem::zeroed();
    if name.len() >= un.sun_path.len() {
        return Err(Errno::E2BIG);
    }
    un.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in un.sun_path.iter_mut().zip(name) {
        *to = *from as c_char;
    }
    (*b).sockaddr = SockAddr::zeroed();
    (&raw mut (*b).sockaddr)
        .cast::<libc::sockaddr_un>()
        .write(un);
    let l = std::mem::offset_of!(libc::sockaddr_un, sun_path) + size;
    (*b).sockaddr_size = l as libc::socklen_t;
    Ok(())
}

unsafe fn parse_unix_address(
    b: *mut sd_bus,
    p: &mut Parser<'_>,
    guid: &mut Option<Vec<u8>>,
) -> Result {
    let (mut path, mut abstract_, mut uid, mut gid) = (None, None, None, None);
    p.keys(&mut [
        ("guid", guid),
        ("path", &mut path),
        ("abstract", &mut abstract_),
        ("uid", &mut uid),
        ("gid", &mut gid),
    ])?;
    match (path, abstract_) {
        (Some(path), None) => set_sockaddr_un(b, &path, path.len() + 1)?,
        (None, Some(name)) => {
            let name = [&[0], name.as_slice()].concat();
            set_sockaddr_un(b, &name, name.len())?;
        }
        _ => return Err(Errno::EINVAL),
    }
    if let Some(uid) = uid {
        (*b).connect_as_uid = parse_uid(number(&uid)?)?;
    }
    if let Some(gid) = gid {
        (*b).connect_as_gid = parse_gid(number(&gid)?)?;
    }
    (*b).is_local = true;
    Ok(())
}

unsafe fn parse_tcp_address(
    b: *mut sd_bus,
    p: &mut Parser<'_>,
    guid: &mut Option<Vec<u8>>,
) -> Result {
    let (mut host, mut port, mut family) = (None, None, None);
    p.keys(&mut [
        ("guid", guid),
        ("host", &mut host),
        ("port", &mut port),
        ("family", &mut family),
    ])?;
    let (Some(host), Some(port)) = (host.and_then(cstring), port.and_then(cstring)) else {
        return Err(Errno::EINVAL);
    };
    let mut hints: libc::addrinfo = std::mem::zeroed();
    hints.ai_socktype = libc::SOCK_STREAM;
    hints.ai_family = match family.as_deref() {
        None => libc::AF_UNSPEC,
        Some(b"ipv4") => libc::AF_INET,
        Some(b"ipv6") => libc::AF_INET6,
        Some(_) => return Err(Errno::EINVAL),
    };
    let mut result = ptr::null_mut();
    let r = libc::getaddrinfo(
        host.as_ptr(),
        port.as_ptr(),
        &raw const hints,
        &raw mut result,
    );
    if r == libc::EAI_SYSTEM {
        return Err(Errno::last());
    }
    if r != 0 {
        return Err(Errno::EADDRNOTAVAIL);
    }
    (*b).sockaddr = SockAddr::zeroed();
    (*b).sockaddr_size = (*result).ai_addrlen;
    ptr::copy_nonoverlapping(
        (*result).ai_addr.cast::<u8>(),
        (&raw mut (*b).sockaddr).cast(),
        ((*result).ai_addrlen as usize).min(size_of::<SockAddr>()),
    );
    libc::freeaddrinfo(result);
    (*b).is_local = false;
    Ok(())
}

unsafe fn parse_exec_address(
    b: *mut sd_bus,
    p: &mut Parser<'_>,
    guid: &mut Option<Vec<u8>>,
) -> Result {
    let mut path = None;
    let mut argv: Vec<Option<Vec<u8>>> = Vec::new();
    while !p.at_end() {
        if p.key("guid", guid)? || p.key("path", &mut path)? {
            continue;
        }
        let Some(rest) = p.rest.strip_prefix(b"argv") else {
            p.skip();
            continue;
        };
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let (n, rest) = rest.split_at(digits);
        // Without a number it is the first one.
        let n: usize = if n.is_empty() {
            0
        } else {
            number(n)?.parse().ok().ok_or(Errno::EINVAL)?
        };
        p.rest = rest.strip_prefix(b"=").ok_or(Errno::EINVAL)?;
        if n > BUS_EXEC_ARGV_MAX {
            return Err(Errno::EINVAL);
        }
        if n >= argv.len() {
            argv.resize(n + 1, None);
        }
        argv[n] = Some(p.value()?);
    }
    let path = path.ok_or(Errno::EINVAL)?;
    if argv.iter().skip(1).any(Option::is_none) {
        return Err(Errno::EINVAL);
    }
    if let Some(name @ None) = argv.first_mut() {
        *name = Some(path.clone());
    }
    let argv: Vec<_> = argv.into_iter().flatten().collect();
    if !argv.is_empty() {
        (*b).exec_argv = crate::ffi::strv(&argv)?;
    }
    (*b).exec_path = to_c(path);
    (*b).is_local = false;
    Ok(())
}

unsafe fn parse_container_unix_address(
    b: *mut sd_bus,
    p: &mut Parser<'_>,
    guid: &mut Option<Vec<u8>>,
) -> Result {
    let (mut machine, mut pid) = (None, None);
    p.keys(&mut [("guid", guid), ("machine", &mut machine), ("pid", &mut pid)])?;
    match (machine, pid) {
        (Some(machine), None) => {
            if !hostname_is_valid(number(&machine)?, ValidHostnameFlags::DOT_HOST) {
                return Err(Errno::EINVAL);
            }
            replace(&raw mut (*b).machine, to_c(machine));
            (*b).nspid = 0;
        }
        (None, Some(pid)) => {
            replace(&raw mut (*b).machine, ptr::null_mut());
            (*b).nspid = parse_pid(number(&pid)?)?;
        }
        _ => return Err(Errno::EINVAL),
    }
    // Old containers have no /run.
    let path = b"/var/run/dbus/system_bus_socket";
    set_sockaddr_un(b, path, path.len() + 1)?;
    (*b).is_local = false;
    Ok(())
}

unsafe fn bus_reset_parsed_address(b: *mut sd_bus) {
    (*b).sockaddr = SockAddr::zeroed();
    (*b).sockaddr_size = 0;
    strv_free((*b).exec_argv);
    (*b).exec_argv = ptr::null_mut();
    replace(&raw mut (*b).exec_path, ptr::null_mut());
    (*b).server_id = Id128::NULL.into();
    replace(&raw mut (*b).machine, ptr::null_mut());
    (*b).nspid = 0;
}

/// Returns whether there was another one.
unsafe fn bus_parse_next_address(b: *mut sd_bus) -> Result<bool> {
    let Some(address) = opt_cs((*b).address) else {
        return Ok(false);
    };
    let mut p = Parser {
        rest: &address[(*b).address_index..],
    };
    if p.rest.is_empty() {
        return Ok(false);
    }
    bus_reset_parsed_address(b);

    let mut guid = None;
    while let Some(c) = p.rest.first() {
        if *c == b';' {
            p.rest = &p.rest[1..];
            continue;
        }
        type Parse = unsafe fn(*mut sd_bus, &mut Parser<'_>, &mut Option<Vec<u8>>) -> Result;
        const TRANSPORTS: [(&[u8], Parse); 4] = [
            (b"unix:", parse_unix_address),
            (b"tcp:", parse_tcp_address),
            (b"unixexec:", parse_exec_address),
            (b"x-machine-unix:", parse_container_unix_address),
        ];
        let known = TRANSPORTS
            .iter()
            .find_map(|(name, parse)| Some((p.rest.strip_prefix(*name)?, parse)));
        if let Some((rest, parse)) = known {
            p.rest = rest;
            parse(b, &mut p, &mut guid)?;
            break;
        }
        match p.rest.iter().position(|c| *c == b';') {
            Some(l) => p.rest = &p.rest[l..],
            None => return Ok(false),
        }
    }
    if let Some(guid) = guid {
        (*b).server_id = sd_id128_from_string(number(&guid)?)?.into();
    }
    (*b).address_index = address.len() - p.rest.len();
    Ok(true)
}

/// Tries one address after the other, until one works.
pub(super) unsafe fn bus_start_address(b: *mut sd_bus) -> c_int {
    loop {
        bus_close_fds(b);
        bus_terminate_busexec(b);

        let has_address = (*b).sockaddr.family() != libc::AF_UNSPEC;
        let r = if !(*b).exec_path.is_null() {
            Some(bus_socket_exec(b))
        } else if !has_address {
            None
        } else if (*b).nspid > 0 || !(*b).machine.is_null() {
            Some(bus_container_connect_socket(b))
        } else {
            Some(bus_socket_connect(b))
        };
        if let Some(r) = r {
            if r >= 0 {
                check!(bus_attach_io_events(b));
                check!(bus_attach_inotify_event(b));
                return r;
            }
            (*b).last_connect_error = -r;
        }

        match bus_parse_next_address(b) {
            Ok(true) => {}
            Ok(false) => {
                return if (*b).last_connect_error > 0 {
                    -(*b).last_connect_error
                } else {
                    -ECONNREFUSED
                };
            }
            Err(e) => return neg(e),
        }
    }
}

pub(super) unsafe fn bus_next_address(b: *mut sd_bus) -> c_int {
    bus_reset_parsed_address(b);
    bus_start_address(b)
}

unsafe fn container_leader(b: *mut sd_bus) -> Result<libc::pid_t> {
    if (*b).nspid > 0 {
        return Ok((*b).nspid);
    }
    let machine = text((*b).machine);
    match container_get_leader(RuntimeScope::User, machine) {
        Err(Errno::EHOSTDOWN | Errno::ENXIO) => container_get_leader(RuntimeScope::System, machine),
        r => r,
    }
}

unsafe fn bus_container_connect_socket(b: *mut sd_bus) -> c_int {
    match container_leader(b) {
        Ok(pid) => (*b).nspid = pid,
        Err(e) => return neg(e),
    }
    let pid = (*b).nspid;
    log_debug!(
        "sd-bus: connecting bus {} to namespace of PID {pid}...",
        Na((*b).description)
    );
    let which = NamespaceSelection::PIDNS
        | NamespaceSelection::MNTNS
        | NamespaceSelection::USERNS
        | NamespaceSelection::ROOT;
    let ns = match namespace_open(pid, which) {
        Ok(ns) => ns,
        Err(e) => {
            return neg(log_debug_errno!(e, "Failed to open namespace of PID {pid}"));
        }
    };
    let fd = check!(bus_socket_new(b));
    bus_socket_take(b, fd);

    let connect = || {
        Errno::result(libc::connect(
            (*b).input_fd,
            (&raw const (*b).sockaddr).cast(),
            (*b).sockaddr_size,
        ))
        .map(drop)
    };
    let r = are_our_namespaces(ns.borrow()).and_then(|ours| {
        if ours {
            return connect();
        }
        // As far as locks go: these are system calls, and what may go to the log before them.
        ::sd_bus::run_in_child(c"(sd-buscntrns)", || {
            namespace_enter(ns.borrow())?;
            // Only a child of this process is in the PID namespace, and its PID is the one that the peer sees.
            ::sd_bus::run_in_child(c"(sd-buscntr)", connect)
        })
    });
    match r {
        Ok(()) => bus_socket_start_auth(b),
        Err(Errno::EINPROGRESS) => 1,
        Err(e) => neg(log_debug_errno!(
            e,
            "Failed to connect to D-Bus socket in namespaces of PID {pid}"
        )),
    }
}
