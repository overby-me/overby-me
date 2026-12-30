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

/// Services are always numbers.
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
        let mut line = Line::new();
        let _ = write!(line, "{port}");
        if line.len >= service_len as usize {
            return libc::EAI_OVERFLOW;
        }
        crate::mem::memcpy(service.cast(), line.as_ptr().cast(), line.len + 1);
    }
    0
}
