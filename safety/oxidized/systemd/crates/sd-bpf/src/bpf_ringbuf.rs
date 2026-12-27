//! The reading side of `BPF_MAP_TYPE_RINGBUF`, which upstream has from libbpf's ringbuf.c.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use sd_basic::{Errno, Result};

use crate::bpf_program::{BPF_MAP_TYPE_RINGBUF, MapInfo, bpf_obj_get_info_by_fd};

const BPF_RINGBUF_BUSY_BIT: u32 = 1 << 31;
const BPF_RINGBUF_DISCARD_BIT: u32 = 1 << 30;
const BPF_RINGBUF_HDR_SZ: usize = 8;

struct Mapping {
    address: *mut u8,
    size: usize,
}

impl Mapping {
    fn new(fd: BorrowedFd<'_>, size: usize, protection: i32, offset: usize) -> Result<Self> {
        // SAFETY: a new mapping, at an address the kernel chooses.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                protection,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            Err(Errno::last())
        } else {
            Ok(Self {
                address: p.cast(),
                size,
            })
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: nothing refers to the mapping of an object that is gone.
        unsafe { libc::munmap(self.address.cast(), self.size) };
    }
}

pub struct RingBuffer<F: AsFd> {
    map: F,
    /// How far we have read, the only page that we may write to.
    consumer: Mapping,
    /// How far the kernel has written, and on the following pages the data, twice in a row so that nothing wraps around.
    producer: Mapping,
    page_size: usize,
    mask: usize,
}

impl<F: AsFd> RingBuffer<F> {
    pub fn new(map: F) -> Result<Self> {
        let info: MapInfo = bpf_obj_get_info_by_fd(map.as_fd())?;
        if info.map_type != BPF_MAP_TYPE_RINGBUF {
            return Err(Errno::EINVAL);
        }
        // SAFETY: sysconf() has no preconditions.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let size = info.max_entries as usize;
        let consumer = Mapping::new(
            map.as_fd(),
            page_size,
            libc::PROT_READ | libc::PROT_WRITE,
            0,
        )?;
        let producer = Mapping::new(
            map.as_fd(),
            page_size + 2 * size,
            libc::PROT_READ,
            page_size,
        )?;
        Ok(Self {
            map,
            consumer,
            producer,
            page_size,
            mask: size - 1,
        })
    }

    /// Becomes readable when there is something to [`consume`](Self::consume).
    pub fn epoll_fd(&self) -> BorrowedFd<'_> {
        self.map.as_fd()
    }

    /// Calls `handler` for each record. An error ends that, the record in question is not seen again.
    pub fn consume(&self, mut handler: impl FnMut(&[u8]) -> Result) -> Result {
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "one walk over the records, where every step holds for the same reason"
        )]
        // SAFETY: the first word of either page is a position that is accessed atomically by the kernel, too. Records
        // before the position of the producer were written completely unless they are marked busy, they start at multiples
        // of 8, and are not overwritten before we have moved the position of the consumer.
        unsafe {
            let consumer = AtomicUsize::from_ptr(self.consumer.address.cast());
            let producer = AtomicUsize::from_ptr(self.producer.address.cast());
            let data = self.producer.address.add(self.page_size);
            let mut position = consumer.load(Ordering::Acquire);
            while position < producer.load(Ordering::Acquire) {
                let record = data.add(position & self.mask);
                let header = AtomicU32::from_ptr(record.cast()).load(Ordering::Acquire);
                if header & BPF_RINGBUF_BUSY_BIT != 0 {
                    break;
                }
                let size = (header & !BPF_RINGBUF_DISCARD_BIT) as usize;
                position += (BPF_RINGBUF_HDR_SZ + size).next_multiple_of(8);
                let r = if header & BPF_RINGBUF_DISCARD_BIT == 0 {
                    handler(std::slice::from_raw_parts(
                        record.add(BPF_RINGBUF_HDR_SZ),
                        size,
                    ))
                } else {
                    Ok(())
                };
                consumer.store(position, Ordering::Release);
                r?;
            }
        }
        Ok(())
    }
}
