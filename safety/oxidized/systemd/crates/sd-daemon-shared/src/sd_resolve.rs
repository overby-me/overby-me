//! `src/libsystemd/sd-resolve`: getaddrinfo() that does not block the event loop. Like upstream in a thread, as the NSS
//! modules behind it can do anything.

use std::ffi::{CStr, CString};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use sd_basic::socket_address::{RawSockaddr, Sockaddr};
use sd_basic::{Errno, Result};
use sd_event::{EventLoop, SourceId};

/// The addresses, or the `EAI_*` code.
pub type ResolveReply = std::result::Result<Vec<Sockaddr>, i32>;

pub type ResolveHandler<M> = Rc<dyn Fn(&mut M, ResolveReply)>;

/// The hints of getaddrinfo().
#[derive(Clone, Copy, Debug, Default)]
pub struct ResolveHints {
    pub flags: i32,
    pub family: i32,
    pub socktype: i32,
}

pub fn gai_strerror(e: i32) -> String {
    // SAFETY: any number will do.
    let s = unsafe { libc::gai_strerror(e) };
    // SAFETY: the string is part of the C library.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}

fn getaddrinfo(node: &CStr, service: &CStr, hints: ResolveHints) -> ResolveReply {
    // SAFETY: all zero is a valid addrinfo.
    let mut h: libc::addrinfo = unsafe { std::mem::zeroed() };
    (h.ai_flags, h.ai_family, h.ai_socktype) = (hints.flags, hints.family, hints.socktype);
    let mut list = std::ptr::null_mut();
    // SAFETY: the strings are terminated, the list is freed below.
    let r =
        unsafe { libc::getaddrinfo(node.as_ptr(), service.as_ptr(), &raw const h, &raw mut list) };
    if r != 0 {
        return Err(r);
    }
    let mut addresses = Vec::new();
    let mut ai: *const libc::addrinfo = list;
    // SAFETY: the list ends with a null pointer, and is not freed yet.
    while let Some(a) = unsafe { ai.as_ref() } {
        let sa = RawSockaddr::fill(|sa, size| {
            #[expect(
                clippy::multiple_unsafe_ops_per_block,
                reason = "one copy, whose size is behind a pointer as well"
            )]
            // SAFETY: the address is as large as the list says, and not more than fits is copied.
            unsafe {
                *size = a.ai_addrlen.min(*size);
                std::ptr::copy_nonoverlapping(a.ai_addr.cast::<u8>(), sa.cast(), *size as usize);
            }
            0
        });
        addresses.extend(sa);
        ai = a.ai_next;
    }
    // SAFETY: the addresses were copied, nothing refers to the list any more.
    unsafe { libc::freeaddrinfo(list) };
    Ok(addresses)
}

/// `sd_resolve_getaddrinfo()`: calls the handler once. Whoever loses interest removes the event source.
pub fn resolve_getaddrinfo<M: 'static>(
    event: &mut EventLoop<M>,
    node: &str,
    service: &str,
    hints: ResolveHints,
    handler: ResolveHandler<M>,
) -> Result<SourceId> {
    let c = |s: &str| CString::new(s).ok().ok_or(Errno::EINVAL);
    let (node, service) = (c(node)?, c(service)?);
    let (reader, writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    let reply = Arc::new(Mutex::new(None));

    let r = reply.clone();
    std::thread::Builder::new()
        .name("sd-resolve".into())
        .spawn(move || {
            let addresses = getaddrinfo(&node, &service, hints);
            *r.lock().unwrap_or_else(PoisonError::into_inner) = Some(addresses);
            // Closing the pipe is the signal.
            drop(writer);
        })
        .map_err(|e| sd_basic::errno::errno_of(&e))?;

    event.add_io_owned(
        reader,
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, _| {
            let r = reply.lock().unwrap_or_else(PoisonError::into_inner).take();
            handler(m, r.unwrap_or(Err(libc::EAI_FAIL)));
            Ok(())
        }),
    )
}
