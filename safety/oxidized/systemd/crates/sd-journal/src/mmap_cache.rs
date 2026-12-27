use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::rc::Rc;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64};

use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno};

use crate::journal_def::{OBJECT_HEADER_SIZE, ObjectType};
use crate::sigbus::{N_SIGBUS_QUEUE, page_size, sigbus_pop};

/// Every object type has a slot of its own, so that looking at an object of one type does not
/// unmap the one of another type that is still in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum MMapCacheCategory {
    Any,
    Data,
    Field,
    Entry,
    DataHashTable,
    FieldHashTable,
    EntryArray,
    Tag,
    Header,
    Pin,
}

const CATEGORY_MAX: usize = MMapCacheCategory::Pin as usize + 1;

pub fn type_to_category(t: ObjectType) -> MMapCacheCategory {
    match t {
        ObjectType::Unused => MMapCacheCategory::Any,
        ObjectType::Data => MMapCacheCategory::Data,
        ObjectType::Field => MMapCacheCategory::Field,
        ObjectType::Entry => MMapCacheCategory::Entry,
        ObjectType::DataHashTable => MMapCacheCategory::DataHashTable,
        ObjectType::FieldHashTable => MMapCacheCategory::FieldHashTable,
        ObjectType::EntryArray => MMapCacheCategory::EntryArray,
        ObjectType::Tag => MMapCacheCategory::Tag,
    }
}

const WINDOWS_MIN: usize = 64;
const UNUSED_MIN: usize = 4;

const WINDOW_SIZE: usize = 8 * 1024 * 1024;

fn page_align(n: usize) -> Option<usize> {
    n.checked_next_multiple_of(page_size())
}

/// A piece of a file in memory. It stays mapped for as long as somebody refers to it, so eviction from
/// the cache never invalidates an object that is still in use.
#[derive(Debug)]
pub struct Window {
    ptr: *mut u8,
    offset: u64,
    size: usize,
    prot: i32,
    invalidated: Cell<bool>,
    /// Not a mapping, but a copy in memory of our own.
    owned: bool,
}

impl Window {
    fn map(fd: RawFd, prot: i32, offset: u64, size: usize) -> Result<Self> {
        // SAFETY: a new shared mapping, which does not replace any other.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                prot,
                libc::MAP_SHARED,
                fd,
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        Ok(Self {
            ptr: p.cast(),
            offset,
            size,
            prot,
            invalidated: Cell::new(false),
            owned: false,
        })
    }

    fn matches(&self, offset: u64, size: usize) -> bool {
        offset >= self.offset && offset + size as u64 <= self.offset + self.size as u64
    }

    fn matches_by_addr(&self, addr: usize) -> bool {
        !self.owned && addr >= self.ptr as usize && addr < self.ptr as usize + self.size
    }

    /// Replaces the window with anonymous pages, so that a file that caused a SIGBUS cannot do so again.
    fn invalidate(&self) {
        if self.invalidated.replace(true) {
            return;
        }
        // SAFETY: replaces exactly the mapping that this window owns.
        let p = unsafe {
            libc::mmap(
                self.ptr.cast(),
                self.size,
                self.prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        assert_eq!(p.cast::<u8>(), self.ptr, "cannot replace a mapping");
    }
}

impl Drop for Window {
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "what is owned was allocated as [u64]"
    )]
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: `ptr` and `size` are from the boxed slice in Mapped::from_bytes().
            drop(unsafe {
                Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    self.ptr.cast::<u64>(),
                    self.size / 8,
                ))
            });
        } else {
            // SAFETY: the window owns the mapping, and nobody refers to it anymore.
            unsafe { libc::munmap(self.ptr.cast(), self.size) };
        }
    }
}

/// A range of a file, little endian, mapped for as long as this exists.
#[derive(Clone, Debug)]
pub struct Mapped {
    window: Rc<Window>,
    p: usize,
    len: usize,
}

impl Mapped {
    /// A copy of `data` that can be accessed like a part of a file.
    pub fn from_bytes(data: &[u8]) -> Self {
        let mut b = vec![0u64; data.len().div_ceil(8)].into_boxed_slice();
        for (d, s) in b.iter_mut().zip(data.chunks(8)) {
            let mut w = [0; 8];
            w[..s.len()].copy_from_slice(s);
            *d = u64::from_ne_bytes(w);
        }
        let size = b.len() * 8;
        let ptr = Box::into_raw(b).cast::<u8>();
        let window = Window {
            ptr,
            offset: 0,
            size,
            prot: libc::PROT_READ | libc::PROT_WRITE,
            invalidated: Cell::new(false),
            owned: true,
        };
        Self {
            window: Rc::new(window),
            p: 0,
            len: data.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn at(&self, i: usize, n: usize) -> *mut u8 {
        assert!(
            i.checked_add(n).is_some_and(|end| end <= self.len),
            "access to byte {i}+{n} of an object of {} bytes",
            self.len
        );
        // SAFETY: in bounds of the range, which is in bounds of the window.
        let p = unsafe { self.window.ptr.add(self.p + i) };
        assert!(
            (p as usize).is_multiple_of(n.max(1)) || n > 8,
            "misaligned access"
        );
        p
    }

    fn at_mut(&self, i: usize, n: usize) -> *mut u8 {
        assert!(
            self.window.prot & libc::PROT_WRITE != 0,
            "write to a file that is open for reading"
        );
        self.at(i, n)
    }

    /// For a byte that another thread changes.
    pub fn atomic_u8(&self, i: usize) -> &AtomicU8 {
        // SAFETY: at_mut() returns a valid and writable address, and the window outlives `self`.
        unsafe { AtomicU8::from_ptr(self.at_mut(i, 1)) }
    }

    pub fn u8(&self, i: usize) -> u8 {
        // SAFETY: at() returns a valid address.
        unsafe { AtomicU8::from_ptr(self.at(i, 1)) }.load(Relaxed)
    }

    pub fn u32(&self, i: usize) -> u32 {
        // SAFETY: at() returns a valid and aligned address.
        u32::from_le(unsafe { AtomicU32::from_ptr(self.at(i, 4).cast()) }.load(Relaxed))
    }

    pub fn u64(&self, i: usize) -> u64 {
        // SAFETY: at() returns a valid and aligned address.
        u64::from_le(unsafe { AtomicU64::from_ptr(self.at(i, 8).cast()) }.load(Relaxed))
    }

    pub fn set_u8(&self, i: usize, v: u8) {
        // SAFETY: at_mut() returns a valid and writable address.
        unsafe { AtomicU8::from_ptr(self.at_mut(i, 1)) }.store(v, Relaxed);
    }

    pub fn set_u32(&self, i: usize, v: u32) {
        // SAFETY: at_mut() returns a valid, aligned and writable address.
        unsafe { AtomicU32::from_ptr(self.at_mut(i, 4).cast()) }.store(v.to_le(), Relaxed);
    }

    pub fn set_u64(&self, i: usize, v: u64) {
        // SAFETY: at_mut() returns a valid, aligned and writable address.
        unsafe { AtomicU64::from_ptr(self.at_mut(i, 8).cast()) }.store(v.to_le(), Relaxed);
    }

    /// For what does not change once it is written, i.e. payload.
    pub fn bytes(&self, i: usize, n: usize) -> &[u8] {
        if n == 0 {
            return &[];
        }
        let p = self.at(i, 1);
        self.at(i + n - 1, 1);
        // SAFETY: both ends are in bounds, and the window outlives `self`.
        unsafe { std::slice::from_raw_parts(p, n) }
    }

    pub fn array<const N: usize>(&self, i: usize) -> [u8; N] {
        let mut a = [0; N];
        a.copy_from_slice(self.bytes(i, N));
        a
    }

    pub fn write(&self, i: usize, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let p = self.at_mut(i, 1);
        self.at(i + data.len() - 1, 1);
        // SAFETY: both ends are in bounds; memmove() because `data` may be in the same file.
        unsafe { std::ptr::copy(data.as_ptr(), p, data.len()) };
    }

    pub fn zero(&self, i: usize, n: usize) {
        if n == 0 {
            return;
        }
        let p = self.at_mut(i, 1);
        self.at(i + n - 1, 1);
        // SAFETY: both ends are in bounds.
        unsafe { std::ptr::write_bytes(p, 0, n) };
    }

    /// The part of `n` bytes from `i` on.
    ///
    /// # Panics
    ///
    /// If it is not in bounds.
    pub fn sub(&self, i: usize, n: usize) -> Self {
        assert!(
            i.checked_add(n).is_some_and(|end| end <= self.len),
            "bytes {i}+{n} of an object of {} bytes",
            self.len
        );
        Self {
            window: self.window.clone(),
            p: self.p + i,
            len: n,
        }
    }
}

#[derive(Debug)]
struct File {
    fd: RawFd,
    prot: i32,
    sigbus: Cell<bool>,
    windows: RefCell<Vec<Rc<Window>>>,
}

#[derive(Debug, Default)]
struct Inner {
    n_windows: usize,
    n_category_cache_hit: u32,
    n_window_list_hit: u32,
    n_missed: u32,
    files: Vec<Rc<File>>,
    /// The windows no category refers to, the one that was used last in front.
    unused: VecDeque<(Rc<File>, Rc<Window>)>,
    windows_by_category: [Option<(Rc<File>, Rc<Window>)>; CATEGORY_MAX],
    keep_always: Vec<Rc<Window>>,
}

impl Inner {
    fn window_free(&mut self, f: &File, w: &Rc<Window>) {
        f.windows.borrow_mut().retain(|i| !Rc::ptr_eq(i, w));
        self.unused.retain(|(_, i)| !Rc::ptr_eq(i, w));
        self.keep_always.retain(|i| !Rc::ptr_eq(i, w));
        for c in &mut self.windows_by_category {
            if c.as_ref().is_some_and(|(_, i)| Rc::ptr_eq(i, w)) {
                *c = None;
            }
        }
        self.n_windows -= 1;
    }

    fn category_detach_window(&mut self, c: MMapCacheCategory) {
        let Some((f, w)) = self.windows_by_category[c as usize].take() else {
            return;
        };
        let used = self
            .windows_by_category
            .iter()
            .flatten()
            .any(|(_, i)| Rc::ptr_eq(i, &w))
            || self.keep_always.iter().any(|i| Rc::ptr_eq(i, &w));
        if !used {
            self.unused.push_front((f, w));
        }
    }

    fn category_attach_window(&mut self, f: &Rc<File>, c: MMapCacheCategory, w: &Rc<Window>) {
        self.category_detach_window(c);
        self.unused.retain(|(_, i)| !Rc::ptr_eq(i, w));
        self.windows_by_category[c as usize] = Some((f.clone(), w.clone()));
    }

    fn add_mmap(
        &mut self,
        f: &File,
        offset: u64,
        size: usize,
        st_size: Option<u64>,
    ) -> Result<Rc<Window>> {
        let in_page = (offset % page_size() as u64) as usize;
        let mut size = size
            .checked_add(in_page)
            .and_then(page_align)
            .ok_or(Errno::EADDRNOTAVAIL)?;
        let mut offset = offset - in_page as u64;

        if size < WINDOW_SIZE {
            let delta = page_align((WINDOW_SIZE - size) / 2).ok_or(Errno::EADDRNOTAVAIL)?;
            offset = offset.saturating_sub(delta as u64);
            size = WINDOW_SIZE;
        }

        if let Some(st_size) = st_size {
            // Mappings that are larger than the file below have undefined behavior.
            if offset >= st_size {
                return Err(Errno::EADDRNOTAVAIL);
            }
            if size as u64 > st_size - offset {
                size = page_align((st_size - offset) as usize).ok_or(Errno::EADDRNOTAVAIL)?;
            }
        }

        let w = loop {
            match Window::map(f.fd, f.prot, offset, size) {
                Ok(w) => break Rc::new(w),
                Err(Errno::ENOMEM) => {
                    // Make room by freeing an unused window, and try again.
                    let Some((f, w)) = self.unused.back().cloned() else {
                        return Err(Errno::ENOMEM);
                    };
                    self.window_free(&f, &w);
                }
                Err(e) => return Err(e),
            }
        };

        if self.n_windows >= WINDOWS_MIN
            && self.unused.len() >= UNUSED_MIN
            && let Some((f, old)) = self.unused.back().cloned()
        {
            self.window_free(&f, &old);
        }
        self.n_windows += 1;
        f.windows.borrow_mut().insert(0, w.clone());
        Ok(w)
    }

    fn process_sigbus(&mut self) {
        let mut found = false;

        loop {
            let addr = match sigbus_pop() {
                Ok(None) => break,
                Ok(Some(addr)) => addr,
                Err(e) => {
                    log_error_errno!(e, "SIGBUS handling failed");
                    std::process::abort();
                }
            };
            match self
                .files
                .iter()
                .find(|f| f.windows.borrow().iter().any(|w| w.matches_by_addr(addr)))
            {
                Some(f) => {
                    f.sigbus.set(true);
                    found = true;
                }
                None => {
                    log_error!("Unknown SIGBUS page, aborting.");
                    std::process::abort();
                }
            }
        }

        // So that no page of these files can trigger another one, which might overrun the queue.
        if found {
            for f in self.files.iter().filter(|f| f.sigbus.get()) {
                for w in f.windows.borrow().iter() {
                    w.invalidate();
                }
            }
        }
    }
}

/// Shared by all files that are open at the same time. Clones refer to the same cache.
#[derive(Clone, Debug, Default)]
pub struct MMapCache(Rc<RefCell<Inner>>);

/// A file that is registered with a cache. Dropping it unmaps what nobody uses anymore.
#[derive(Debug)]
pub struct MMapFileDescriptor {
    cache: MMapCache,
    file: Rc<File>,
}

pub fn mmap_cache_new() -> MMapCache {
    MMapCache::default()
}

/// The caller keeps `fd` open for as long as the result exists.
pub fn mmap_cache_add_fd(m: &MMapCache, fd: BorrowedFd<'_>, prot: i32) -> MMapFileDescriptor {
    let file = Rc::new(File {
        fd: fd.as_raw_fd(),
        prot,
        sigbus: Cell::new(false),
        windows: RefCell::new(Vec::new()),
    });
    m.0.borrow_mut().files.push(file.clone());
    MMapFileDescriptor {
        cache: m.clone(),
        file,
    }
}

pub fn mmap_cache_fd_cache(f: &MMapFileDescriptor) -> &MMapCache {
    &f.cache
}

pub fn mmap_cache_fd_got_sigbus(f: &MMapFileDescriptor) -> bool {
    if N_SIGBUS_QUEUE.load(SeqCst) != 0 {
        f.cache.0.borrow_mut().process_sigbus();
    }
    f.file.sigbus.get()
}

/// The object at `offset`, as long as its header says, if the window of the category has all of it. This is the
/// common case, and there is one lookup instead of two.
pub(crate) fn mmap_cache_fd_get_object(
    f: &MMapFileDescriptor,
    c: MMapCacheCategory,
    offset: u64,
    st_size: u64,
) -> Option<Mapped> {
    if f.file.sigbus.get() {
        return None;
    }
    let mut m = f.cache.0.borrow_mut();
    let (file, w) = m.windows_by_category[c as usize].as_ref()?;
    if !Rc::ptr_eq(file, &f.file) || !w.matches(offset, OBJECT_HEADER_SIZE as usize) {
        return None;
    }
    let end = st_size.min(w.offset + w.size as u64);
    let mut o = Mapped {
        window: w.clone(),
        p: (offset - w.offset) as usize,
        len: OBJECT_HEADER_SIZE as usize,
    };
    let size = o.u64(8);
    if size < OBJECT_HEADER_SIZE || size > end.checked_sub(offset)? {
        return None;
    }
    o.len = size as usize;
    m.n_category_cache_hit += 1;
    Some(o)
}

/// `st_size` is the size of the file, if known.
pub fn mmap_cache_fd_get(
    f: &MMapFileDescriptor,
    c: MMapCacheCategory,
    keep_always: bool,
    offset: u64,
    size: usize,
    st_size: Option<u64>,
) -> Result<Mapped> {
    if size == 0 {
        return Err(Errno::EINVAL);
    }

    if f.file.sigbus.get() {
        return Err(Errno::EIO);
    }

    let mut m = f.cache.0.borrow_mut();

    if let Some((file, w)) = &m.windows_by_category[c as usize]
        && Rc::ptr_eq(file, &f.file)
        && w.matches(offset, size)
    {
        let w = w.clone();
        m.n_category_cache_hit += 1;
        if keep_always && !m.keep_always.iter().any(|i| Rc::ptr_eq(i, &w)) {
            m.keep_always.push(w.clone());
        }
        let p = (offset - w.offset) as usize;
        return Ok(Mapped {
            window: w,
            p,
            len: size,
        });
    }

    let hit = f
        .file
        .windows
        .borrow()
        .iter()
        .find(|w| w.matches(offset, size))
        .cloned();
    let w = match hit {
        Some(w) => {
            m.n_window_list_hit += 1;
            w
        }
        None => {
            m.category_detach_window(c);
            m.n_missed += 1;
            m.add_mmap(&f.file, offset, size, st_size)?
        }
    };

    if keep_always && !m.keep_always.iter().any(|i| Rc::ptr_eq(i, &w)) {
        m.keep_always.push(w.clone());
    }
    m.category_attach_window(&f.file, c, &w);
    let p = (offset - w.offset) as usize;
    Ok(Mapped {
        window: w,
        p,
        len: size,
    })
}

pub fn mmap_cache_stats_log_debug(m: &MMapCache) {
    let m = m.0.borrow();
    log_debug!(
        "mmap cache statistics: {} category cache hit, {} window list hit, {} miss, {} files, {} windows, {} unused",
        m.n_category_cache_hit,
        m.n_window_list_hit,
        m.n_missed,
        m.files.len(),
        m.n_windows,
        m.unused.len()
    );
}

impl Drop for MMapFileDescriptor {
    fn drop(&mut self) {
        let mut m = self.cache.0.borrow_mut();
        // While the windows can still be found by address.
        m.process_sigbus();
        let windows = self.file.windows.borrow().clone();
        for w in &windows {
            m.window_free(&self.file, w);
        }
        m.files.retain(|f| !Rc::ptr_eq(f, &self.file));
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use super::*;

    #[test]
    fn windows_are_shared_and_evicted() {
        let px = sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, nix::fcntl::OFlag::O_RDWR)
            .unwrap();
        nix::unistd::ftruncate(&px, 1024 * 1024 * 1024).unwrap();
        let m = mmap_cache_new();
        let fx = mmap_cache_add_fd(&m, px.as_fd(), libc::PROT_READ);

        let p = mmap_cache_fd_get(&fx, MMapCacheCategory::Any, false, 1, 2, None).unwrap();
        let q = mmap_cache_fd_get(&fx, MMapCacheCategory::Any, false, 1, 2, None).unwrap();
        assert!(Rc::ptr_eq(&p.window, &q.window));

        let q = mmap_cache_fd_get(
            &fx,
            MMapCacheCategory::Data,
            false,
            16 * 1024 * 1024,
            2,
            None,
        )
        .unwrap();
        assert!(!Rc::ptr_eq(&p.window, &q.window));
        let q = mmap_cache_fd_get(&fx, MMapCacheCategory::Data, false, 1, 2, None).unwrap();
        assert!(Rc::ptr_eq(&p.window, &q.window));

        for i in 0..100u64 {
            mmap_cache_fd_get(
                &fx,
                MMapCacheCategory::Any,
                false,
                i * 10 * 1024 * 1024,
                2,
                None,
            )
            .unwrap();
        }
        assert!(m.0.borrow().n_windows <= WINDOWS_MIN + 1);
        // Evicted from the cache or not, what is referred to can be read.
        assert_eq!(p.u8(0), 0);
    }
}
