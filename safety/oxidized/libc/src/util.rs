use core::ffi::{c_char, CStr};

/// A system call with up to six arguments, each as wide as a register. What it returns has `-errno` in it.
macro_rules! sys {
    ($n:expr $(, $a:expr)*) => {{
        let a = [$($a as usize),*];
        let mut all = [0_usize; 6];
        let mut i = 0;
        while i < a.len() {
            all[i] = a[i];
            i += 1;
        }
        crate::arch::syscall6($n, all)
    }};
}
pub(crate) use sys;

/// A line of text on the stack, cut off where it is full.
pub struct Line {
    pub bytes: [u8; 512],
    pub len: usize,
}

impl Line {
    pub const fn new() -> Self {
        Self {
            bytes: [0; 512],
            len: 0,
        }
    }

    pub fn push(&mut self, s: &[u8]) {
        let n = s.len().min(self.bytes.len() - 1 - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s[..n]);
        self.len += n;
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// With the NUL, which push() leaves room for.
    pub fn as_ptr(&self) -> *const c_char {
        self.bytes.as_ptr().cast()
    }

    pub fn write_to(&self, fd: i32) {
        // SAFETY: the buffer has this many bytes.
        unsafe { sys!(libc::SYS_write, fd, self.bytes.as_ptr(), self.len) };
    }
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.push(s.as_bytes());
        Ok(())
    }
}

pub unsafe fn bytes<'a>(s: *const c_char) -> &'a [u8] {
    CStr::from_ptr(s).to_bytes()
}

/// Decimal digits and nothing else.
pub fn number(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    s.iter().try_fold(0_u64, |n, c| {
        c.is_ascii_digit()
            .then_some(n)?
            .checked_mul(10)?
            .checked_add(u64::from(c - b'0'))
    })
}

/// A whole file, or `None` if it is not there or has more than `max` bytes. In memory of malloc(), which the caller has to give back with [`File`].
pub struct File {
    p: *mut u8,
    len: usize,
}

impl File {
    pub unsafe fn read(path: *const c_char, max: usize) -> Option<Self> {
        let fd = sys!(
            libc::SYS_openat,
            libc::AT_FDCWD,
            path,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0
        );
        if fd < 0 {
            return None;
        }
        let file = Self::read_fd(fd as i32, max);
        sys!(libc::SYS_close, fd);
        file
    }

    pub unsafe fn read_fd(fd: i32, max: usize) -> Option<Self> {
        let mut file = Self {
            p: core::ptr::null_mut(),
            len: 0,
        };
        let mut size = 0;
        loop {
            if file.len == size {
                size = if size == 0 { 4096 } else { size * 2 };
                let p = crate::malloc::realloc(file.p.cast(), size).cast::<u8>();
                if p.is_null() {
                    return None;
                }
                file.p = p;
            }
            let n = sys!(libc::SYS_read, fd, file.p.add(file.len), size - file.len);
            match n {
                0 => return Some(file),
                n if n == -(libc::EINTR as isize) => {}
                n if n < 0 || file.len + n as usize > max => return None,
                n => file.len += n as usize,
            }
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: read() has written this many, and `p` is not null then.
        unsafe { core::slice::from_raw_parts(self.p, self.len) }
    }
}

impl Drop for File {
    fn drop(&mut self) {
        // SAFETY: it comes from realloc() and nobody else has it.
        unsafe { crate::malloc::free(self.p.cast()) }
    }
}

/// The caller's buffer, cut into strings and arrays as in the functions that end in `_r`.
pub struct Buffer {
    p: *mut u8,
    left: usize,
}

impl Buffer {
    pub unsafe fn new(p: *mut c_char, len: usize) -> Self {
        Self {
            p: p.cast(),
            left: len,
        }
    }

    pub fn aligned<T>(&mut self, n: usize) -> Option<*mut T> {
        let pad = self.p.align_offset(align_of::<T>());
        let size = pad.checked_add(n.checked_mul(size_of::<T>())?)?;
        if size > self.left {
            return None;
        }
        // That much is left, and it belongs to the caller of new().
        let r = self.p.wrapping_add(pad).cast();
        self.p = self.p.wrapping_add(size);
        self.left -= size;
        Some(r)
    }

    pub fn string(&mut self, s: &[u8]) -> Option<*mut c_char> {
        let p = self.aligned::<u8>(s.len() + 1)?;
        // SAFETY: there is room for the string and a NUL.
        unsafe { p.copy_from_nonoverlapping(s.as_ptr(), s.len()) };
        // SAFETY: as above.
        unsafe { p.wrapping_add(s.len()).write(0) };
        Some(p.cast())
    }
}

/// A `static mut`. Functions of C that return a pointer into one say themselves that they are not for several threads at once, and the others have a lock.
pub unsafe fn global<T>(p: *mut T) -> &'static mut T {
    &mut *p
}
