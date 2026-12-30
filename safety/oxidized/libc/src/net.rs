use crate::errno::{check, get, set};
use crate::util::{sys, Line};
use core::ffi::{c_char, c_int, c_uint};
use core::fmt::Write as _;
use core::net::{Ipv4Addr, Ipv6Addr};
use core::ptr::null_mut;
use libc::{ifreq, sockaddr, sockaddr_in, sockaddr_in6, socklen_t, IF_NAMESIZE};

unsafe fn with_socket(request: u64, r: &mut ifreq) -> bool {
    let fd = check(sys!(
        libc::SYS_socket,
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        0
    ));
    if fd < 0 {
        return false;
    }
    let done = check(sys!(libc::SYS_ioctl, fd, request, &raw mut *r)) >= 0;
    sys!(libc::SYS_close, fd);
    done
}

#[no_mangle]
pub unsafe extern "C" fn if_nametoindex(name: *const c_char) -> c_uint {
    let n = crate::mem::strlen(name);
    if n >= IF_NAMESIZE {
        set(libc::ENODEV);
        return 0;
    }
    let mut r: ifreq = core::mem::zeroed();
    crate::mem::memcpy(r.ifr_name.as_mut_ptr().cast(), name.cast(), n);
    if with_socket(libc::SIOCGIFINDEX, &mut r) {
        r.ifr_ifru.ifru_ifindex as c_uint
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn if_indextoname(index: c_uint, out: *mut c_char) -> *mut c_char {
    let mut r: ifreq = core::mem::zeroed();
    r.ifr_ifru.ifru_ifindex = index as c_int;
    if !with_socket(libc::SIOCGIFNAME, &mut r) {
        if get() == libc::ENODEV {
            set(libc::ENXIO);
        }
        return null_mut();
    }
    crate::mem::strncpy(out, r.ifr_name.as_ptr(), IF_NAMESIZE)
}

/// The address in text, with the interface for one that is only valid there.
unsafe fn numeric(a: *const sockaddr, line: &mut Line) -> Option<u16> {
    match c_int::from((*a).sa_family) {
        libc::AF_INET => {
            let a = &*a.cast::<sockaddr_in>();
            let _ = write!(line, "{}", Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes()));
            Some(u16::from_be(a.sin_port))
        }
        libc::AF_INET6 => {
            let a = &*a.cast::<sockaddr_in6>();
            let ip = Ipv6Addr::from(a.sin6_addr.s6_addr);
            let _ = write!(line, "{ip}");
            if a.sin6_scope_id != 0 {
                let mut name = [0 as c_char; IF_NAMESIZE];
                let local = ip.is_unicast_link_local() || ip.octets()[..2] == [0xff, 0x02];
                if local && !if_indextoname(a.sin6_scope_id, name.as_mut_ptr()).is_null() {
                    line.push(b"%");
                    line.push(crate::util::bytes(name.as_ptr()));
                } else {
                    let _ = write!(line, "%{}", a.sin6_scope_id);
                }
            }
            Some(u16::from_be(a.sin6_port))
        }
        _ => None,
    }
}

#[no_mangle]
pub unsafe extern "C" fn getnameinfo(
    a: *const sockaddr,
    len: socklen_t,
    host: *mut c_char,
    host_len: socklen_t,
    service: *mut c_char,
    service_len: socklen_t,
    flags: c_int,
) -> c_int {
    let family = if len >= 2 {
        c_int::from((*a).sa_family)
    } else {
        0
    };
    let needed = match family {
        libc::AF_INET => size_of::<sockaddr_in>(),
        libc::AF_INET6 => size_of::<sockaddr_in6>() - 4,
        _ => return libc::EAI_FAMILY,
    };
    if (len as usize) < needed {
        return libc::EAI_FAMILY;
    }
    let mut line = Line::new();
    let Some(port) = numeric(a, &mut line) else {
        return libc::EAI_FAMILY;
    };
    if !host.is_null() && host_len > 0 {
        let named = if flags & libc::NI_NUMERICHOST == 0 {
            crate::resolve::name_of(&*a)
        } else {
            None
        };
        if named.is_none() && flags & libc::NI_NAMEREQD != 0 {
            return libc::EAI_NONAME;
        }
        let line = named.unwrap_or(line);
        if line.len >= host_len as usize {
            return libc::EAI_OVERFLOW;
        }
        crate::mem::memcpy(host.cast(), line.as_ptr().cast(), line.len + 1);
    }
    if !service.is_null() && service_len > 0 {
        let named = if flags & libc::NI_NUMERICSERV == 0 {
            crate::resolve::service_of(port, flags & libc::NI_DGRAM != 0)
        } else {
            None
        };
        let line = named.unwrap_or_else(|| {
            let mut line = Line::new();
            let _ = write!(line, "{port}");
            line
        });
        if line.len >= service_len as usize {
            return libc::EAI_OVERFLOW;
        }
        crate::mem::memcpy(service.cast(), line.as_ptr().cast(), line.len + 1);
    }
    0
}

/// What `getifaddrs()` returns: an entry, and what it points to.
#[repr(C)]
struct Interface {
    entry: libc::ifaddrs,
    name: [c_char; IF_NAMESIZE],
    address: libc::sockaddr_storage,
    mask: libc::sockaddr_storage,
    other: libc::sockaddr_storage,
    statistics: [u8; 128],
    /// 0 for an address.
    link: c_uint,
}

const NLMSG_ALIGN: usize = 4;

/// Asks the kernel for all links or all addresses, and gives each answer to `each`: its fixed part, and a function that finds an attribute.
unsafe fn dump(
    kind: u16,
    fixed: usize,
    mut each: impl for<'a> FnMut(&'a [u8], &dyn Fn(u16) -> Option<&'a [u8]>) -> bool,
) -> c_int {
    let fd = sys!(
        libc::SYS_socket,
        libc::AF_NETLINK,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC,
        libc::NETLINK_ROUTE
    );
    if fd < 0 {
        return -fd as c_int;
    }
    // struct nlmsghdr, and struct rtgenmsg for all families.
    let mut request = [0_u8; 20];
    request[..4].copy_from_slice(&20_u32.to_ne_bytes());
    request[4..6].copy_from_slice(&kind.to_ne_bytes());
    let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
    request[6..8].copy_from_slice(&flags.to_ne_bytes());
    let mut error = 0;
    if sys!(libc::SYS_sendto, fd, request.as_ptr(), 20, 0, 0, 0) < 0 {
        error = libc::EIO;
    }
    const SIZE: usize = 32 << 10;
    let buffer = crate::malloc::malloc(SIZE).cast::<u8>();
    if buffer.is_null() {
        error = libc::ENOMEM;
    }
    'all: while error == 0 {
        let n = sys!(libc::SYS_recvfrom, fd, buffer, SIZE, 0, 0, 0);
        if n <= 0 {
            error = if n == 0 { libc::EIO } else { -n as c_int };
            break;
        }
        let mut rest = core::slice::from_raw_parts(buffer, n as usize);
        while rest.len() >= 16 {
            let len = u32::from_ne_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            let is = c_int::from(u16::from_ne_bytes([rest[4], rest[5]]));
            if len < 16 || len > rest.len() || is == libc::NLMSG_ERROR {
                error = libc::EIO;
                break 'all;
            }
            if is == libc::NLMSG_DONE {
                break 'all;
            }
            if len >= 16 + fixed {
                let (head, attributes) = rest[16..len].split_at(fixed);
                let find = |wanted: u16| {
                    let mut a = attributes;
                    while a.len() >= 4 {
                        let len = usize::from(u16::from_ne_bytes([a[0], a[1]]));
                        if len < 4 || len > a.len() {
                            return None;
                        }
                        if u16::from_ne_bytes([a[2], a[3]]) == wanted {
                            return Some(&a[4..len]);
                        }
                        a = a.get(len.next_multiple_of(NLMSG_ALIGN)..).unwrap_or(&[]);
                    }
                    None
                };
                if !each(head, &find) {
                    error = libc::ENOMEM;
                    break 'all;
                }
            }
            rest = rest.get(len.next_multiple_of(NLMSG_ALIGN)..).unwrap_or(&[]);
        }
    }
    crate::malloc::free(buffer.cast());
    sys!(libc::SYS_close, fd);
    error
}

fn number_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_ne_bytes)
}

/// An address in the form of a socket's.
unsafe fn put(
    out: *mut libc::sockaddr_storage,
    family: u8,
    ip: &[u8],
    scope: u32,
) -> *mut sockaddr {
    if let Ok(b) = <[u8; 4]>::try_from(ip) {
        let a = &mut *out.cast::<sockaddr_in>();
        a.sin_family = u16::from(family);
        a.sin_addr.s_addr = u32::from_ne_bytes(b);
    } else if let Ok(b) = <[u8; 16]>::try_from(ip) {
        let a = &mut *out.cast::<sockaddr_in6>();
        a.sin6_family = u16::from(family);
        a.sin6_addr.s6_addr = b;
        if b[0] == 0xfe && b[1] & 0xc0 == 0x80 {
            a.sin6_scope_id = scope;
        }
    }
    out.cast()
}

#[no_mangle]
pub unsafe extern "C" fn getifaddrs(out: *mut *mut libc::ifaddrs) -> c_int {
    const RTM_GETLINK: u16 = 18;
    const RTM_GETADDR: u16 = 22;
    let first = core::cell::Cell::new(null_mut::<Interface>());
    let last = core::cell::Cell::new(null_mut::<Interface>());
    let new = || {
        let i = crate::malloc::calloc(1, size_of::<Interface>()).cast::<Interface>();
        if !i.is_null() {
            if last.get().is_null() {
                first.set(i);
            } else {
                (*last.get()).entry.ifa_next = i.cast();
            }
            last.set(i);
            (*i).entry.ifa_name = (*i).name.as_mut_ptr();
        }
        i
    };
    let set_name = |i: *mut Interface, name: Option<&[u8]>| {
        let name = name.unwrap_or(b"");
        let n = name
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(name.len())
            .min(IF_NAMESIZE - 1);
        crate::mem::memcpy((*i).name.as_mut_ptr().cast(), name.as_ptr().cast(), n);
    };
    // struct ifinfomsg: IFLA_ADDRESS, IFLA_BROADCAST, IFLA_IFNAME, IFLA_STATS
    let mut error = dump(RTM_GETLINK, 16, |head, find| {
        let i = new();
        if i.is_null() {
            return false;
        }
        set_name(i, find(3));
        (*i).entry.ifa_flags = number_at(head, 8);
        (*i).link = number_at(head, 4);
        for (attribute, broadcast) in [(1, false), (2, true)] {
            let Some(b) = find(attribute) else { continue };
            let place = if broadcast {
                &raw mut (*i).other
            } else {
                &raw mut (*i).address
            };
            let a = &mut *place.cast::<libc::sockaddr_ll>();
            a.sll_family = libc::AF_PACKET as u16;
            a.sll_ifindex = number_at(head, 4) as c_int;
            a.sll_hatype = u16::from_ne_bytes([head[2], head[3]]);
            let n = b.len().min(a.sll_addr.len());
            a.sll_halen = n as u8;
            a.sll_addr[..n].copy_from_slice(&b[..n]);
            if broadcast {
                (*i).entry.ifa_ifu = place.cast();
            } else {
                (*i).entry.ifa_addr = place.cast();
            }
        }
        if let Some(s) = find(7) {
            let n = s.len().min(128);
            crate::mem::memcpy((&raw mut (*i).statistics).cast(), s.as_ptr().cast(), n);
            (*i).entry.ifa_data = (*i).statistics.as_mut_ptr().cast();
        }
        true
    });
    if error == 0 {
        let links = first.get();
        // struct ifaddrmsg: IFA_ADDRESS, IFA_LOCAL, IFA_LABEL, IFA_BROADCAST
        error = dump(RTM_GETADDR, 8, |head, find| {
            let i = new();
            if i.is_null() {
                return false;
            }
            let (family, bits, index) = (head[0], usize::from(head[1]), number_at(head, 4));
            // What the first pass has found of its link.
            let mut link = links;
            while !link.is_null() && (*link).link != index {
                link = (*link).entry.ifa_next.cast();
            }
            let mut name = None;
            if !link.is_null() {
                (*i).entry.ifa_flags = (*link).entry.ifa_flags;
                name = Some(crate::util::bytes((*link).entry.ifa_name));
            }
            set_name(i, find(3).or(name));
            let (address, local) = (find(1), find(2));
            if let Some(ip) = local.or(address) {
                (*i).entry.ifa_addr = put(&raw mut (*i).address, family, ip, index);
                let mut mask = [0_u8; 16];
                let len = ip.len().min(16);
                for (k, b) in mask[..len].iter_mut().enumerate() {
                    *b = !(0xff_u32 >> bits.saturating_sub(k * 8).min(8)) as u8;
                }
                (*i).entry.ifa_netmask = put(&raw mut (*i).mask, family, &mask[..len], 0);
            }
            // The broadcast address, or the other end of a tunnel. Without either the kernel repeats our own.
            let other = find(4).or(address.filter(|_| local.is_some()));
            if let Some(ip) = other {
                (*i).entry.ifa_ifu = put(&raw mut (*i).other, family, ip, index);
            }
            true
        });
    }
    if error != 0 {
        freeifaddrs(first.get().cast());
        return crate::errno::fail(error);
    }
    *out = first.get().cast();
    0
}

#[no_mangle]
pub unsafe extern "C" fn freeifaddrs(mut i: *mut libc::ifaddrs) {
    while !i.is_null() {
        let next = (*i).ifa_next;
        crate::malloc::free(i.cast());
        i = next;
    }
}

/// An array that ends with an index of 0, in one block with the names.
#[no_mangle]
pub unsafe extern "C" fn if_nameindex() -> *mut libc::if_nameindex {
    let mut all = null_mut();
    if getifaddrs(&raw mut all) < 0 {
        return null_mut();
    }
    let links = || {
        let mut i = all;
        core::iter::from_fn(move || {
            while !i.is_null() {
                let now = i;
                i = (*i).ifa_next;
                let link = (*now.cast::<Interface>()).link;
                if link != 0 {
                    return Some((link, (*now).ifa_name));
                }
            }
            None
        })
    };
    let n = links().count();
    let head = (n + 1) * size_of::<libc::if_nameindex>();
    let out = crate::malloc::calloc(1, head + n * IF_NAMESIZE).cast::<libc::if_nameindex>();
    if !out.is_null() {
        let names = out.cast::<u8>().add(head).cast::<c_char>();
        for (k, (index, name)) in links().enumerate() {
            let to = names.add(k * IF_NAMESIZE);
            crate::mem::strcpy(to, name);
            *out.add(k) = libc::if_nameindex {
                if_index: index,
                if_name: to,
            };
        }
    }
    freeifaddrs(all);
    out
}

#[no_mangle]
pub unsafe extern "C" fn if_freenameindex(p: *mut libc::if_nameindex) {
    crate::malloc::free(p.cast());
}
