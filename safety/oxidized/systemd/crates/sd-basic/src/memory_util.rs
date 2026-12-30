//! `src/basic/memory-util.c`

/// Overwrites secrets in a way the compiler does not optimize out.
pub fn explicit_bzero_safe(p: &mut [u8]) {
    // SAFETY: the pointer is valid for as many bytes.
    unsafe { libc::explicit_bzero(p.as_mut_ptr().cast(), p.len()) }
}

pub fn page_size() -> usize {
    // SAFETY: plain query, which cannot fail for this name.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

pub fn memeqbyte(byte: u8, data: &[u8]) -> bool {
    data.iter().all(|b| *b == byte)
}

pub fn memeqzero(data: &[u8]) -> bool {
    memeqbyte(0, data)
}

/// Numbers, and structures of numbers: what the kernel hands out as bytes.
///
/// # Safety
/// All contents are valid.
pub unsafe trait Plain: Copy {
    /// `None` if there are not enough bytes. What is more than that is not looked at.
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let is_enough = bytes.len() >= size_of::<Self>();
        // SAFETY: there are enough bytes, and all contents are valid.
        is_enough.then(|| unsafe { bytes.as_ptr().cast::<Self>().read_unaligned() })
    }
}

macro_rules! plain {
    ($($type:ty),+ $(,)?) => {
        $(
            // SAFETY: a number, or a structure of the kernel that has only numbers.
            unsafe impl Plain for $type {}
        )+
    };
}
plain!(i32, u32, i64, u64);
plain!(
    libc::in6_pktinfo,
    libc::in_pktinfo,
    libc::sockaddr_in,
    libc::sockaddr_in6,
    libc::sockaddr_nl,
    libc::sockaddr_vm,
    libc::timeval,
    libc::ucred,
);

/// Bytes that are erased when dropped, upstream's `erase_and_free()` and `CLEANUP_ERASE()`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Erased(Vec<u8>);

impl From<Vec<u8>> for Erased {
    fn from(v: Vec<u8>) -> Self {
        Self(v)
    }
}

impl std::ops::Deref for Erased {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::DerefMut for Erased {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl AsRef<[u8]> for Erased {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for Erased {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Erased({} bytes)", self.0.len())
    }
}

impl Drop for Erased {
    fn drop(&mut self) {
        explicit_bzero_safe(&mut self.0);
    }
}
