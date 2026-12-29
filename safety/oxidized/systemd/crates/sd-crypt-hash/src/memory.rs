use sd_basic::{Errno, Result};

/// Overwrites the values with zeros in a way the compiler does not optimize out.
pub fn erase<T: Copy>(values: &mut [T]) {
    // SAFETY: the memory of the slice. All types here are numbers, for which zeros are fine.
    unsafe { libc::explicit_bzero(values.as_mut_ptr().cast(), size_of_val(values)) }
}

/// Memory for the methods that need a lot of it, which is erased in the end.
pub struct Memory<T: Copy>(Vec<T>);

impl<T: Copy> Memory<T> {
    /// `ENOMEM` rather than an abort, since the size comes from the setting.
    pub fn new(value: T, len: usize) -> Result<Self> {
        let mut memory = Vec::new();
        memory.try_reserve_exact(len).map_err(|_e| Errno::ENOMEM)?;
        memory.resize(len, value);
        Ok(Self(memory))
    }
}

impl<T: Copy> std::ops::Deref for Memory<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T: Copy> std::ops::DerefMut for Memory<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<T: Copy> Drop for Memory<T> {
    fn drop(&mut self) {
        erase(&mut self.0);
    }
}
