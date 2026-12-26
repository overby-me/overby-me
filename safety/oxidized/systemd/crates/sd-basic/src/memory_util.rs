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
