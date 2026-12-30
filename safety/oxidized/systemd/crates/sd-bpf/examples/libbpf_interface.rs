//! The functions of libbpf for reading ring buffers, and the one that makes links, over ours, for the kernel's selftests: see `tests/upstream.rs`. It is
//! loaded before libbpf, which still loads the programs, and never installed.

#![allow(clippy::missing_safety_doc)]

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::ptr::null_mut;

use sd_basic::Errno;
use sd_bpf::bpf_link::bpf_program_attach_cgroup;
use sd_bpf::bpf_program::{BPF_CGROUP_INET_EGRESS, MapInfo, bpf_obj_get_info_by_fd};
use sd_bpf::bpf_ringbuf::RingBuffer;

type Callback = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> c_int;

pub struct Ring {
    ours: RingBuffer<BorrowedFd<'static>>,
    fd: RawFd,
    callback: Callback,
    context: *mut c_void,
}

pub struct Rings {
    #[expect(clippy::vec_box, reason = "the tests keep pointers to them")]
    rings: Vec<Box<Ring>>,
    epoll: OwnedFd,
}

fn failed(e: Errno) -> c_int {
    // SAFETY: always sound.
    unsafe { *libc::__errno_location() = e as c_int };
    -(e as c_int)
}

impl Ring {
    /// How many records there were, or the first error of the caller. Ours has no limit, so it ends with an error that nobody sees.
    fn consume(&self, limit: usize) -> c_int {
        let (n, error) = (Cell::new(0), Cell::new(0));
        let _ = self.ours.consume(|record| {
            // SAFETY: the function of the caller, which only reads.
            let r = unsafe {
                (self.callback)(
                    self.context,
                    record.as_ptr().cast_mut().cast(),
                    record.len(),
                )
            };
            if r < 0 {
                error.set(r);
                return Err(Errno::ECANCELED);
            }
            n.set(n.get() + 1);
            if n.get() as usize == limit {
                return Err(Errno::ECANCELED);
            }
            Ok(())
        });
        if error.get() < 0 {
            error.get()
        } else {
            n.get()
        }
    }

    /// The positions of the reader and of the kernel, for the functions that systemd has no use for
    fn positions(&self) -> [usize; 2] {
        // SAFETY: sysconf() has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        [0, page].map(|offset| {
            // SAFETY: a new mapping, that is gone before anybody else sees it.
            unsafe {
                let p = libc::mmap(
                    null_mut(),
                    page,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    self.fd,
                    offset as libc::off_t,
                );
                assert_ne!(p, libc::MAP_FAILED);
                let position = p.cast::<usize>().read_volatile();
                libc::munmap(p, page);
                position
            }
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__new(
    fd: c_int,
    callback: Callback,
    context: *mut c_void,
    _options: *const c_void,
) -> *mut Rings {
    // SAFETY: always sound, and the descriptor is new.
    let epoll = match Errno::result(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) }) {
        Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
        Err(e) => {
            failed(e);
            return null_mut();
        }
    };
    let rings = Box::into_raw(Box::new(Rings {
        rings: Vec::new(),
        epoll,
    }));
    // SAFETY: what is above.
    unsafe {
        if ring_buffer__add(rings, fd, callback, context) < 0 {
            ring_buffer__free(rings);
            return null_mut();
        }
    }
    rings
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__add(
    rings: *mut Rings,
    fd: c_int,
    callback: Callback,
    context: *mut c_void,
) -> c_int {
    // SAFETY: the caller has a map that lasts longer than this.
    let ours = match RingBuffer::new(unsafe { BorrowedFd::borrow_raw(fd) }) {
        Ok(r) => r,
        Err(e) => return failed(e),
    };
    // SAFETY: from ring_buffer__new().
    let rings = unsafe { &mut *rings };
    let mut event = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: rings.rings.len() as u64,
    };
    // SAFETY: two descriptors that are open, and an event.
    let r = unsafe {
        libc::epoll_ctl(
            rings.epoll.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            ours.epoll_fd().as_raw_fd(),
            &raw mut event,
        )
    };
    if let Err(e) = Errno::result(r) {
        return failed(e);
    }
    rings.rings.push(Box::new(Ring {
        ours,
        fd,
        callback,
        context,
    }));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__free(rings: *mut Rings) {
    if !rings.is_null() {
        // SAFETY: from ring_buffer__new(), once.
        drop(unsafe { Box::from_raw(rings) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__poll(rings: *mut Rings, timeout: c_int) -> c_int {
    // SAFETY: from ring_buffer__new().
    let rings = unsafe { &*rings };
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
    // SAFETY: room for this many events.
    let r = unsafe { libc::epoll_wait(rings.epoll.as_raw_fd(), events.as_mut_ptr(), 8, timeout) };
    let ready = match Errno::result(r) {
        Ok(n) => &events[..n as usize],
        Err(e) => return failed(e),
    };
    let mut sum = 0;
    for event in ready {
        let n = rings.rings[event.u64 as usize].consume(usize::MAX);
        if n < 0 {
            return n;
        }
        sum += n;
    }
    sum
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__consume_n(rings: *mut Rings, limit: usize) -> c_int {
    // SAFETY: from ring_buffer__new().
    let rings = unsafe { &*rings };
    let mut sum = 0;
    for ring in &rings.rings {
        let n = ring.consume(limit - sum as usize);
        if n < 0 {
            return n;
        }
        sum += n;
        if sum as usize == limit {
            break;
        }
    }
    sum
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__consume(rings: *mut Rings) -> c_int {
    // SAFETY: as the caller says.
    unsafe { ring_buffer__consume_n(rings, usize::MAX) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring_buffer__ring(rings: *mut Rings, i: u32) -> *const Ring {
    // SAFETY: from ring_buffer__new().
    if let Some(r) = unsafe { &*rings }.rings.get(i as usize) {
        &raw const **r
    } else {
        failed(Errno::ERANGE);
        std::ptr::null()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring__consume(ring: *const Ring) -> c_int {
    // SAFETY: from ring_buffer__ring().
    unsafe { &*ring }.consume(usize::MAX)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring__map_fd(ring: *const Ring) -> c_int {
    // SAFETY: from ring_buffer__ring().
    unsafe { &*ring }.fd
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring__size(ring: *const Ring) -> usize {
    // SAFETY: from ring_buffer__ring().
    let info: MapInfo = bpf_obj_get_info_by_fd(unsafe { &*ring }.ours.epoll_fd()).unwrap();
    info.max_entries as usize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring__consumer_pos(ring: *const Ring) -> usize {
    // SAFETY: from ring_buffer__ring().
    unsafe { &*ring }.positions()[0]
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring__producer_pos(ring: *const Ring) -> usize {
    // SAFETY: from ring_buffer__ring().
    unsafe { &*ring }.positions()[1]
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ring__avail_data_size(ring: *const Ring) -> usize {
    // SAFETY: from ring_buffer__ring().
    let [consumer, producer] = unsafe { &*ring }.positions();
    producer - consumer
}

/// `bpf_program__attach_cgroup()` calls this. Ours is only for a cgroup, the rest goes to libbpf.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bpf_link_create(
    program: c_int,
    target: c_int,
    attach_type: u32,
    options: *const c_void,
) -> c_int {
    if attach_type != BPF_CGROUP_INET_EGRESS {
        // SAFETY: the function of the same name.
        return unsafe {
            let f = libc::dlsym(libc::RTLD_NEXT, c"bpf_link_create".as_ptr());
            let f: unsafe extern "C" fn(c_int, c_int, u32, *const c_void) -> c_int =
                std::mem::transmute(f);
            f(program, target, attach_type, options)
        };
    }
    // SAFETY: descriptors of the caller.
    let (program, target) = unsafe {
        (
            BorrowedFd::borrow_raw(program),
            BorrowedFd::borrow_raw(target),
        )
    };
    match bpf_program_attach_cgroup(program, target, attach_type) {
        Ok(link) => link.into_raw_fd(),
        Err(e) => failed(e),
    }
}
