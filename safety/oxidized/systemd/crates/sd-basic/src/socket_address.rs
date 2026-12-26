//! The half of upstream's socket-util.c that is about addresses. All of this can be found in
//! [`crate::socket_util`] too.

use crate::errno::errno_of;
use crate::escape::cescape;
use crate::format_ifname::{FormatIfnameFlag, format_ifname_full};
use crate::in_addr_util::in_addr_to_string;
use crate::parse_util::{parse_boolean, safe_atou};
use crate::path_util::path_equal_or_inode_same;
use crate::table_lookup::{
    Table, table_from_string, table_from_string_fallback, table_to_string, table_to_string_fallback,
};
use crate::{Errno, Result};
use std::ffi::CStr;
use std::mem::{MaybeUninit, offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::OnceLock;

/// The size of `sun_path`.
pub const SUN_PATH_LEN: usize = 108;

const SUN_PATH_OFFSET: usize = offset_of!(libc::sockaddr_un, sun_path);

/// `union sockaddr_union`, with the size of the address where it varies.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Sockaddr {
    Inet(SocketAddrV4),
    Inet6(SocketAddrV6),
    /// The bytes of `sun_path` as far as the size of the address covers them: with the trailing
    /// NUL for sockets in the file system, with a leading one for abstract ones, and empty for
    /// unnamed ones.
    Unix(Vec<u8>),
    Netlink {
        pid: u32,
        groups: u32,
    },
    Vsock {
        cid: u32,
        port: u32,
    },
    /// Of another family, the bytes are what follows the family.
    Other {
        family: i32,
        data: Vec<u8>,
    },
}

/// A socket address as the kernel wants it.
pub struct RawSockaddr {
    storage: libc::sockaddr_storage,
    size: libc::socklen_t,
}

impl RawSockaddr {
    /// Room for any address, to be filled in by a system call.
    fn empty() -> Self {
        Self {
            // SAFETY: made of numbers, which may be zero.
            storage: unsafe { std::mem::zeroed() },
            size: size_of::<libc::sockaddr_storage>() as libc::socklen_t,
        }
    }

    fn new<T: Copy>(sa: T) -> Self {
        let mut raw = Self::empty();
        const { Self::assert_fits::<T>() };
        // SAFETY: it fits, and the storage is aligned for all address types.
        unsafe { (&raw mut raw.storage).cast::<T>().write(sa) };
        raw.size = size_of::<T>() as libc::socklen_t;
        raw
    }

    /// The opposite of [`Self::new`], whatever the family. Only for address types, which are valid
    /// with any contents.
    fn get<T: Copy>(&self) -> T {
        const { Self::assert_fits::<T>() };
        // SAFETY: as above, and all of the storage is initialized.
        unsafe { (&raw const self.storage).cast::<T>().read() }
    }

    const fn assert_fits<T>() {
        assert!(
            size_of::<T>() <= size_of::<libc::sockaddr_storage>(),
            "not the type of an address"
        );
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the storage is fully initialized plain data.
        unsafe {
            std::slice::from_raw_parts(
                (&raw const self.storage).cast(),
                size_of::<libc::sockaddr_storage>(),
            )
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and any byte pattern is valid.
        unsafe {
            std::slice::from_raw_parts_mut(
                (&raw mut self.storage).cast(),
                size_of::<libc::sockaddr_storage>(),
            )
        }
    }

    pub fn as_ptr(&self) -> *const libc::sockaddr {
        (&raw const self.storage).cast()
    }

    pub fn as_mut_ptr(&mut self) -> *mut libc::sockaddr {
        (&raw mut self.storage).cast()
    }

    pub fn len(&self) -> libc::socklen_t {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Calls something like `getsockname()` with room for an address.
    pub fn fill(
        f: impl FnOnce(*mut libc::sockaddr, *mut libc::socklen_t) -> libc::c_int,
    ) -> Result<Sockaddr> {
        let mut raw = Self::empty();
        let mut size = raw.size;
        Errno::result(f(raw.as_mut_ptr(), &raw mut size))?;
        raw.size = size;
        Ok(raw.to_sockaddr())
    }

    pub fn to_sockaddr(&self) -> Sockaddr {
        let family = i32::from(self.storage.ss_family);
        let size = (self.size as usize).min(size_of::<libc::sockaddr_storage>());
        match family {
            libc::AF_INET => {
                let sa: libc::sockaddr_in = self.get();
                Sockaddr::Inet(SocketAddrV4::new(
                    Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr)),
                    u16::from_be(sa.sin_port),
                ))
            }
            libc::AF_INET6 => {
                let sa: libc::sockaddr_in6 = self.get();
                Sockaddr::Inet6(SocketAddrV6::new(
                    Ipv6Addr::from(sa.sin6_addr.s6_addr),
                    u16::from_be(sa.sin6_port),
                    sa.sin6_flowinfo,
                    sa.sin6_scope_id,
                ))
            }
            libc::AF_UNIX => {
                Sockaddr::Unix(self.bytes()[SUN_PATH_OFFSET..size.max(SUN_PATH_OFFSET)].to_vec())
            }
            libc::AF_NETLINK => {
                let sa: libc::sockaddr_nl = self.get();
                Sockaddr::Netlink {
                    pid: sa.nl_pid,
                    groups: sa.nl_groups,
                }
            }
            libc::AF_VSOCK => {
                let sa: libc::sockaddr_vm = self.get();
                Sockaddr::Vsock {
                    cid: sa.svm_cid,
                    port: sa.svm_port,
                }
            }
            _ => Sockaddr::Other {
                family,
                data: self.bytes()[2..size.max(2)].to_vec(),
            },
        }
    }
}

impl Sockaddr {
    pub fn family(&self) -> i32 {
        match self {
            Sockaddr::Inet(_) => libc::AF_INET,
            Sockaddr::Inet6(_) => libc::AF_INET6,
            Sockaddr::Unix(_) => libc::AF_UNIX,
            Sockaddr::Netlink { .. } => libc::AF_NETLINK,
            Sockaddr::Vsock { .. } => libc::AF_VSOCK,
            Sockaddr::Other { family, .. } => *family,
        }
    }

    /// `sockaddr_set_in_addr()`
    pub fn from_in_addr(a: IpAddr, port: u16) -> Self {
        match a {
            IpAddr::V4(a) => Sockaddr::Inet(SocketAddrV4::new(a, port)),
            IpAddr::V6(a) => Sockaddr::Inet6(SocketAddrV6::new(a, port, 0, 0)),
        }
    }

    pub fn to_raw(&self) -> RawSockaddr {
        let with_bytes = |family: i32, data: &[u8]| {
            let mut raw = RawSockaddr::empty();
            raw.storage.ss_family = family as libc::sa_family_t;
            let n = data.len().min(size_of::<libc::sockaddr_storage>() - 2);
            raw.bytes_mut()[2..2 + n].copy_from_slice(&data[..n]);
            raw.size = (2 + n) as libc::socklen_t;
            raw
        };
        match self {
            Sockaddr::Inet(a) => RawSockaddr::new(libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: a.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*a.ip()).to_be(),
                },
                sin_zero: [0; 8],
            }),
            Sockaddr::Inet6(a) => RawSockaddr::new(libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: a.ip().octets(),
                },
                sin6_scope_id: a.scope_id(),
            }),
            Sockaddr::Unix(path) => with_bytes(libc::AF_UNIX, path),
            Sockaddr::Netlink { pid, groups } => {
                // SAFETY: all zeroes is valid, and there is a private member to be zeroed.
                let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
                sa.nl_family = libc::AF_NETLINK as libc::sa_family_t;
                sa.nl_pid = *pid;
                sa.nl_groups = *groups;
                RawSockaddr::new(sa)
            }
            Sockaddr::Vsock { cid, port } => {
                // SAFETY: as above.
                let mut sa: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
                sa.svm_family = libc::AF_VSOCK as libc::sa_family_t;
                sa.svm_cid = *cid;
                sa.svm_port = *port;
                RawSockaddr::new(sa)
            }
            Sockaddr::Other { family, data } => with_bytes(*family, data),
        }
    }
}

/// The value of a socket option of fixed size; `EIO` if the kernel has another idea of the size.
/// Only for types that are valid with any contents.
pub(crate) fn getsockopt<T: Copy>(fd: BorrowedFd<'_>, level: i32, optname: i32) -> Result<T> {
    let mut v = MaybeUninit::<T>::zeroed();
    let mut size = size_of::<T>() as libc::socklen_t;
    // SAFETY: the buffer has the size that is passed along.
    Errno::result(unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            level,
            optname,
            v.as_mut_ptr().cast(),
            &raw mut size,
        )
    })?;
    if size as usize != size_of::<T>() {
        return Err(Errno::EIO);
    }
    // SAFETY: all of it was initialized, and the callers pick types that are valid with any contents.
    Ok(unsafe { v.assume_init() })
}

/// The value of a socket option that is a list of plain items.
pub(crate) fn getsockopt_vec<T: Copy + Default>(
    fd: BorrowedFd<'_>,
    level: i32,
    optname: i32,
    mut n: usize,
) -> Result<Vec<T>> {
    loop {
        let mut v = vec![T::default(); n];
        let mut size = (n * size_of::<T>()) as libc::socklen_t;
        // SAFETY: the buffer has the size that is passed along.
        let r = Errno::result(unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                level,
                optname,
                v.as_mut_ptr().cast(),
                &raw mut size,
            )
        });
        let got = size as usize / size_of::<T>();
        match r {
            Ok(_) => {
                v.truncate(got);
                return Ok(v);
            }
            // The kernel tells how much it needs.
            Err(Errno::ERANGE) if got > n => n = got,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn setsockopt_bytes(
    fd: BorrowedFd<'_>,
    level: i32,
    optname: i32,
    value: &[u8],
) -> Result {
    // SAFETY: the pointer goes with its size.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            optname,
            value.as_ptr().cast(),
            value.len() as libc::socklen_t,
        )
    })
    .map(drop)
}

pub fn getsockopt_int(fd: BorrowedFd<'_>, level: i32, optname: i32) -> Result<i32> {
    getsockopt(fd, level, optname)
}

/// Booleans are passed as `b.into()`.
pub fn setsockopt_int(fd: BorrowedFd<'_>, level: i32, optname: i32, value: i32) -> Result {
    setsockopt_bytes(fd, level, optname, &value.to_ne_bytes())
}

/// `ENODATA` if the peer is in a namespace where we cannot see its PID.
pub fn getpeercred(fd: BorrowedFd<'_>) -> Result<libc::ucred> {
    let u: libc::ucred = getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED)?;
    // UID and GID would be translated to the overflow IDs instead.
    if u.pid <= 0 {
        Err(Errno::ENODATA)
    } else {
        Ok(u)
    }
}

pub fn getsockname(fd: BorrowedFd<'_>) -> Result<Sockaddr> {
    // SAFETY: the pointers are those of a buffer and its size.
    RawSockaddr::fill(|sa, size| unsafe { libc::getsockname(fd.as_raw_fd(), sa, size) })
}

pub fn getpeername(fd: BorrowedFd<'_>) -> Result<Sockaddr> {
    // SAFETY: the pointers are those of a buffer and its size.
    RawSockaddr::fill(|sa, size| unsafe { libc::getpeername(fd.as_raw_fd(), sa, size) })
}

pub fn bind(fd: BorrowedFd<'_>, sa: &Sockaddr) -> Result {
    let raw = sa.to_raw();
    // SAFETY: address and size belong together.
    Errno::result(unsafe { libc::bind(fd.as_raw_fd(), raw.as_ptr(), raw.len()) }).map(drop)
}

pub fn connect(fd: BorrowedFd<'_>, sa: &Sockaddr) -> Result {
    let raw = sa.to_raw();
    // SAFETY: address and size belong together.
    Errno::result(unsafe { libc::connect(fd.as_raw_fd(), raw.as_ptr(), raw.len()) }).map(drop)
}

/// An address along with the kind of socket for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SocketAddress {
    pub sockaddr: Sockaddr,
    /// `SOCK_STREAM` and so on, 0 if unknown.
    pub socket_type: i32,
    /// Usually 0, except for netlink.
    pub protocol: i32,
}

string_table! {
    pub enum SocketAddressBindIpv6Only {
        Default = "default",
        Both = "both",
        Ipv6Only = "ipv6-only",
    }
}

pub fn socket_address_bind_ipv6_only_or_bool_from_string(
    s: &str,
) -> Option<SocketAddressBindIpv6Only> {
    match parse_boolean(s) {
        Ok(true) => Some(SocketAddressBindIpv6Only::Ipv6Only),
        Ok(false) => Some(SocketAddressBindIpv6Only::Both),
        Err(_) => SocketAddressBindIpv6Only::from_string(s),
    }
}

const SOCKET_ADDRESS_TYPE_TABLE: &Table = &[
    (libc::SOCK_STREAM, "Stream"),
    (libc::SOCK_DGRAM, "Datagram"),
    (libc::SOCK_RAW, "Raw"),
    (libc::SOCK_RDM, "ReliableDatagram"),
    (libc::SOCK_SEQPACKET, "SequentialPacket"),
    (libc::SOCK_DCCP, "DatagramCongestionControl"),
];

pub fn socket_address_type_to_string(t: i32) -> Option<&'static str> {
    table_to_string(SOCKET_ADDRESS_TYPE_TABLE, t)
}

pub fn socket_address_type_from_string(s: &str) -> Option<i32> {
    table_from_string(SOCKET_ADDRESS_TYPE_TABLE, s)
}

const NETLINK_FAMILY_TABLE: &Table = &[
    (libc::NETLINK_ROUTE, "route"),
    (libc::NETLINK_FIREWALL, "firewall"),
    (4, "inet-diag"),
    (libc::NETLINK_NFLOG, "nflog"),
    (libc::NETLINK_XFRM, "xfrm"),
    (libc::NETLINK_SELINUX, "selinux"),
    (libc::NETLINK_ISCSI, "iscsi"),
    (libc::NETLINK_AUDIT, "audit"),
    (libc::NETLINK_FIB_LOOKUP, "fib-lookup"),
    (libc::NETLINK_CONNECTOR, "connector"),
    (libc::NETLINK_NETFILTER, "netfilter"),
    (libc::NETLINK_IP6_FW, "ip6-fw"),
    (libc::NETLINK_DNRTMSG, "dnrtmsg"),
    (libc::NETLINK_KOBJECT_UEVENT, "kobject-uevent"),
    (libc::NETLINK_GENERIC, "generic"),
    (libc::NETLINK_SCSITRANSPORT, "scsitransport"),
    (libc::NETLINK_ECRYPTFS, "ecryptfs"),
    (libc::NETLINK_RDMA, "rdma"),
];

/// The number for families without a name.
pub fn netlink_family_to_string_alloc(family: i32) -> Result<String> {
    table_to_string_fallback(NETLINK_FAMILY_TABLE, family, i32::MAX)
}

pub fn netlink_family_from_string(s: &str) -> Result<i32> {
    table_from_string_fallback(NETLINK_FAMILY_TABLE, s, i32::MAX)
}

pub fn socket_address_family(a: &SocketAddress) -> i32 {
    a.sockaddr.family()
}

/// Whether address and type make sense. `strict` adds what only holds for sockets we create.
pub fn socket_address_verify(a: &SocketAddress, strict: bool) -> Result {
    let stream_or_dgram = [0, libc::SOCK_STREAM, libc::SOCK_DGRAM];
    let types: &[i32] = match &a.sockaddr {
        Sockaddr::Inet(sa) if sa.port() == 0 => return Err(Errno::EINVAL),
        Sockaddr::Inet6(sa) if sa.port() == 0 => return Err(Errno::EINVAL),
        Sockaddr::Inet(_) | Sockaddr::Inet6(_) | Sockaddr::Vsock { .. } => &stream_or_dgram,
        Sockaddr::Unix(path) => {
            // getsockname() appends a NUL to paths that take up all of sun_path.
            if path.len() > SUN_PATH_LEN + usize::from(!strict) {
                return Err(Errno::EINVAL);
            }
            if strict && path.first().is_some_and(|c| *c != 0) {
                // The size must include the terminating NUL, and nothing after it.
                match path.iter().position(|c| *c == 0) {
                    Some(n) if n + 1 == path.len() => {}
                    _ => return Err(Errno::EINVAL),
                }
            }
            &[0, libc::SOCK_STREAM, libc::SOCK_DGRAM, libc::SOCK_SEQPACKET]
        }
        Sockaddr::Netlink { .. } => &[0, libc::SOCK_RAW, libc::SOCK_DGRAM],
        Sockaddr::Other { .. } => return Err(Errno::EAFNOSUPPORT),
    };
    if types.contains(&a.socket_type) {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

/// The notation that `ListenStream=` and the like use. Invalid addresses are an error.
pub fn socket_address_print(a: &SocketAddress) -> Result<String> {
    // Not strict, since the kernel allows for more, and that shall be printable.
    socket_address_verify(a, false)?;
    if let Sockaddr::Netlink { groups, .. } = a.sockaddr {
        return Ok(format!(
            "{} {groups}",
            netlink_family_to_string_alloc(a.protocol)?
        ));
    }
    sockaddr_pretty(&a.sockaddr, false, true)
}

pub fn socket_address_can_accept(a: &SocketAddress) -> bool {
    matches!(a.socket_type, libc::SOCK_STREAM | libc::SOCK_SEQPACKET)
}

/// Unlike `==` this looks through links in paths, and invalid addresses equal none.
pub fn socket_address_equal(a: &SocketAddress, b: &SocketAddress) -> bool {
    if socket_address_verify(a, false).is_err() || socket_address_verify(b, false).is_err() {
        return false;
    }
    if a.socket_type != b.socket_type {
        return false;
    }
    match (&a.sockaddr, &b.sockaddr) {
        (Sockaddr::Inet(x), Sockaddr::Inet(y)) => x == y,
        (Sockaddr::Inet6(x), Sockaddr::Inet6(y)) => x.ip() == y.ip() && x.port() == y.port(),
        (Sockaddr::Unix(x), Sockaddr::Unix(y)) => {
            match (socket_address_get_path(a), socket_address_get_path(b)) {
                (Some(x), Some(y)) => path_equal_or_inode_same(x, y, 0),
                _ => !x.is_empty() && x == y,
            }
        }
        (Sockaddr::Netlink { groups: x, .. }, Sockaddr::Netlink { groups: y, .. }) => {
            a.protocol == b.protocol && x == y
        }
        (Sockaddr::Vsock { .. }, Sockaddr::Vsock { .. }) => a.sockaddr == b.sockaddr,
        _ => false,
    }
}

/// The path of a socket in the file system.
pub fn socket_address_get_path(a: &SocketAddress) -> Option<&str> {
    match &a.sockaddr {
        Sockaddr::Unix(path) => sockaddr_un_path(path),
        _ => None,
    }
}

fn sockaddr_un_path(path: &[u8]) -> Option<&str> {
    let end = path.iter().position(|c| *c == 0).unwrap_or(path.len());
    std::str::from_utf8(&path[..end])
        .ok()
        .filter(|p| !p.is_empty())
}

/// Removes a socket from the file system. False if it is not in the file system.
pub fn sockaddr_un_unlink(sa: &Sockaddr) -> Result<bool> {
    let Sockaddr::Unix(path) = sa else {
        return Err(Errno::EPROTOTYPE);
    };
    match sockaddr_un_path(path) {
        None => Ok(false),
        Some(p) => std::fs::remove_file(p)
            .map(|()| true)
            .map_err(|e| errno_of(&e)),
    }
}

pub fn socket_address_unlink(a: &SocketAddress) -> Result<bool> {
    if socket_address_family(a) == libc::AF_UNIX {
        sockaddr_un_unlink(&a.sockaddr)
    } else {
        Ok(false)
    }
}

/// Whether this is the address that socket is bound to, and it is of that type.
pub fn socket_address_matches_fd(a: &SocketAddress, fd: BorrowedFd<'_>) -> bool {
    let b = || -> Result<SocketAddress> {
        Ok(SocketAddress {
            sockaddr: getsockname(fd)?,
            socket_type: getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_TYPE)?,
            protocol: if a.protocol == 0 {
                0
            } else {
                getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_PROTOCOL)?
            },
        })
    };
    b().is_ok_and(|b| a.protocol == b.protocol && socket_address_equal(a, &b))
}

pub fn socket_ipv6_is_supported() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    if let Some(b) = CACHED.get() {
        return *b;
    }
    match nix::unistd::access("/proc/net/if_inet6", nix::unistd::AccessFlags::F_OK) {
        Ok(()) => *CACHED.get_or_init(|| true),
        Err(Errno::ENOENT) => *CACHED.get_or_init(|| false),
        Err(e) => {
            log_debug_errno!(
                e,
                "Unexpected error when checking whether /proc/net/if_inet6 exists"
            );
            false
        }
    }
}

/// Like [`socket_ipv6_is_supported`], and it is not turned off for all interfaces.
pub fn socket_ipv6_is_enabled() -> bool {
    if !socket_ipv6_is_supported() {
        return false;
    }
    let v = match crate::sysctl_util::sysctl_read_ip_property(
        libc::AF_INET6,
        Some("all"),
        "disable_ipv6",
    ) {
        Ok(v) => v,
        Err(e) => {
            log_debug_errno!(
                e,
                "Unexpected error reading 'net.ipv6.conf.all.disable_ipv6' sysctl"
            );
            return true;
        }
    };
    match parse_boolean(&v) {
        Ok(disabled) => !disabled,
        Err(e) => {
            log_debug_errno!(e, "Failed to pare 'net.ipv6.conf.all.disable_ipv6' sysctl");
            true
        }
    }
}

/// 32 bits wide, for the sake of `AF_VSOCK`.
pub fn sockaddr_port(sa: &Sockaddr) -> Result<u32> {
    match sa {
        Sockaddr::Inet(a) => Ok(a.port().into()),
        Sockaddr::Inet6(a) => Ok(a.port().into()),
        Sockaddr::Vsock { port, .. } => Ok(*port),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

pub fn sockaddr_in_addr(sa: &Sockaddr) -> Option<IpAddr> {
    match sa {
        Sockaddr::Inet(a) => Some(IpAddr::V4(*a.ip())),
        Sockaddr::Inet6(a) => Some(IpAddr::V6(*a.ip())),
        _ => None,
    }
}

/// `translate_ipv6` prints IPv4 addresses mapped into IPv6 as IPv4.
pub fn sockaddr_pretty(sa: &Sockaddr, translate_ipv6: bool, include_port: bool) -> Result<String> {
    let v4 = |a: Ipv4Addr, port: u16| {
        if include_port {
            format!("{a}:{port}")
        } else {
            a.to_string()
        }
    };
    Ok(match sa {
        Sockaddr::Inet(sa) => v4(*sa.ip(), sa.port()),
        Sockaddr::Inet6(sa) => match sa.ip().to_ipv4_mapped().filter(|_| translate_ipv6) {
            Some(a) => v4(a, sa.port()),
            None => {
                let a = in_addr_to_string(IpAddr::V6(*sa.ip()));
                let scope = match sa.scope_id() {
                    0 => String::new(),
                    id => format!(
                        "%{}",
                        format_ifname_full(id as i32, FormatIfnameFlag::Ifindex)
                            .unwrap_or_default()
                    ),
                };
                if include_port {
                    format!("[{a}]:{}{scope}", sa.port())
                } else {
                    format!("{a}{scope}")
                }
            }
        },
        Sockaddr::Unix(path) => match path.as_slice() {
            [] | [0] => "<unnamed>".into(),
            // Names we would refuse to parse, but they may come from others.
            [0, name @ ..] => format!("@{}", cescape(name)),
            [path @ .., 0] | path => cescape(path),
        },
        Sockaddr::Vsock { cid, port } => match (include_port, *cid) {
            (true, libc::VMADDR_CID_ANY) => format!("vsock::{port}"),
            (true, cid) => format!("vsock:{cid}:{port}"),
            (false, cid) => format!("vsock:{cid}"),
        },
        Sockaddr::Netlink { .. } | Sockaddr::Other { .. } => return Err(Errno::EOPNOTSUPP),
    })
}

/// For `AF_UNIX` the PID and UID, since the addresses of clients are typically unnamed there.
pub fn getpeername_pretty(fd: BorrowedFd<'_>, include_port: bool) -> Result<String> {
    let sa = getpeername(fd)?;
    if matches!(sa, Sockaddr::Unix(_)) {
        let ucred = getpeercred(fd)?;
        return Ok(format!("PID {}/UID {}", ucred.pid, ucred.uid));
    }
    sockaddr_pretty(&sa, true, include_port)
}

/// Does not translate mapped addresses, the difference matters for listening sockets.
pub fn getsockname_pretty(fd: BorrowedFd<'_>) -> Result<String> {
    sockaddr_pretty(&getsockname(fd)?, false, true)
}

/// The host name for the address, which may query DNS. Without one it is the address.
pub fn socknameinfo_pretty(sa: &Sockaddr) -> Result<String> {
    const NI_IDN: libc::c_int = 32;
    let raw = sa.to_raw();
    let mut host = [0u8; libc::NI_MAXHOST as usize];
    // SAFETY: the pointers go with their sizes, and the result is NUL terminated on success.
    let r = unsafe {
        libc::getnameinfo(
            raw.as_ptr(),
            raw.len(),
            host.as_mut_ptr().cast(),
            host.len() as libc::socklen_t,
            std::ptr::null_mut(),
            0,
            NI_IDN,
        )
    };
    if r == 0 {
        let host = CStr::from_bytes_until_nul(&host).map_err(|_e| Errno::EINVAL)?;
        return Ok(host.to_string_lossy().into_owned());
    }
    if r == libc::EAI_SYSTEM {
        log_debug_errno!(
            std::io::Error::last_os_error(),
            "getnameinfo() failed, ignoring"
        );
    } else {
        // SAFETY: takes any number.
        let e = unsafe { libc::gai_strerror(r) };
        // SAFETY: the strings are static.
        let e = unsafe { CStr::from_ptr(e) };
        log_debug!("getnameinfo() failed, ignoring: {}", e.to_string_lossy());
    }
    sockaddr_pretty(sa, true, true)
}

/// Compares only IP addresses and CIDs, not ports. Other families are never equal.
pub fn sockaddr_equal(a: &Sockaddr, b: &Sockaddr) -> bool {
    match (a, b) {
        (Sockaddr::Inet(_), Sockaddr::Inet(_)) | (Sockaddr::Inet6(_), Sockaddr::Inet6(_)) => {
            sockaddr_in_addr(a) == sockaddr_in_addr(b)
        }
        (Sockaddr::Vsock { cid: x, .. }, Sockaddr::Vsock { cid: y, .. }) => x == y,
        _ => false,
    }
}

/// `/path` or `@abstract`. A path that is too long for a socket address is `ENAMETOOLONG`; it can
/// be reached with [`crate::socket_util::connect_unix_path`]. All else is `EINVAL`.
pub fn sockaddr_un_set_path(path: &str) -> Result<Sockaddr> {
    let (abstract_name, bytes) = match path.as_bytes() {
        [_] | [] => return Err(Errno::EINVAL),
        [b'@', name @ ..] => (true, name),
        [b'/', ..] => (false, path.as_bytes()),
        _ => return Err(Errno::EINVAL),
    };
    // Stricter than the kernel, which does not need the NUL, since other programs may.
    if path.len() + 1 > SUN_PATH_LEN {
        return Err(if abstract_name {
            Errno::EINVAL
        } else {
            Errno::ENAMETOOLONG
        });
    }
    // The NUL is part of the address for paths, but not for abstract names.
    Ok(Sockaddr::Unix(if abstract_name {
        [&[0], bytes].concat()
    } else {
        [bytes, &[0]].concat()
    }))
}

/// `EPROTO` if it is not an `AF_UNIX` address. The type is left open.
pub fn socket_address_parse_unix(s: &str) -> Result<SocketAddress> {
    if !s.starts_with(['/', '@']) {
        return Err(Errno::EPROTO);
    }
    Ok(SocketAddress {
        sockaddr: sockaddr_un_set_path(s)?,
        socket_type: 0,
        protocol: 0,
    })
}

/// Always false for valid addresses, as [`sockaddr_equal`] is for `AF_UNIX`; so upstream has it.
pub fn socket_address_equal_unix(a: &str, b: &str) -> Result<bool> {
    let (a, b) = (socket_address_parse_unix(a)?, socket_address_parse_unix(b)?);
    Ok(sockaddr_equal(&a.sockaddr, &b.sockaddr))
}

pub fn vsock_parse_port(s: &str) -> Result<u32> {
    // Port 0 is not special here, unlike for IP.
    match safe_atou(s)? {
        libc::VMADDR_PORT_ANY => Err(Errno::EINVAL),
        u => Ok(u),
    }
}

/// A number or one of the names of the special ones.
pub fn vsock_parse_cid(s: &str) -> Result<u32> {
    match s {
        "hypervisor" => Ok(libc::VMADDR_CID_HYPERVISOR),
        "local" => Ok(libc::VMADDR_CID_LOCAL),
        "host" => Ok(libc::VMADDR_CID_HOST),
        "any" | "-1" => Ok(libc::VMADDR_CID_ANY),
        _ => safe_atou(s),
    }
}

/// `vsock:CID:PORT`, optionally with the type, as in `vsock-stream:`. `EPROTO` for all else.
pub fn socket_address_parse_vsock(s: &str) -> Result<SocketAddress> {
    let (prefix, rest) = s.split_once(':').ok_or(Errno::EPROTO)?;
    let socket_type = match prefix {
        "vsock" => 0,
        "vsock-dgram" => libc::SOCK_DGRAM,
        "vsock-seqpacket" => libc::SOCK_SEQPACKET,
        "vsock-stream" => libc::SOCK_STREAM,
        _ => return Err(Errno::EPROTO),
    };
    let (cid, port) = rest.split_once(':').ok_or(Errno::EINVAL)?;
    let port = vsock_parse_port(port)?;
    let cid = if cid.is_empty() {
        libc::VMADDR_CID_ANY
    } else {
        vsock_parse_cid(cid)?
    };
    Ok(SocketAddress {
        sockaddr: Sockaddr::Vsock { cid, port },
        socket_type,
        protocol: 0,
    })
}

/// Not 0, 1, 2 or `VMADDR_CID_ANY`, which are special.
pub fn vsock_cid_is_regular(cid: u32) -> bool {
    cid > 2 && cid < u32::MAX
}

#[cfg(test)]
#[path = "tests/socket_address.rs"]
mod tests;
