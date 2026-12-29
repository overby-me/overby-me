//! `src/fundamental/memory-util.h`

use core::ops::{Deref, DerefMut};
use core::sync::atomic::{Ordering, compiler_fence};

/// Overwrites `data`, also if nobody reads it afterwards.
pub fn explicit_bzero_safe(data: &mut [u8]) {
    for b in data {
        // SAFETY: a reference.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// `CLEANUP_ERASE()`: bytes that are erased when they go away.
pub struct Erase<T: AsMut<[u8]>>(pub T);

impl<T: AsMut<[u8]>> Deref for Erase<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: AsMut<[u8]>> DerefMut for Erase<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: AsMut<[u8]>> Drop for Erase<T> {
    fn drop(&mut self) {
        explicit_bzero_safe(self.0.as_mut());
    }
}

/// Whether the address of `data` is a multiple of `alignment`.
pub fn is_aligned(data: &[u8], alignment: usize) -> bool {
    data.as_ptr().addr().is_multiple_of(alignment)
}

/// The next multiple of 4. `usize::MAX` if there is none.
pub const fn ALIGN4(n: usize) -> usize {
    match n.checked_next_multiple_of(4) {
        Some(n) => n,
        None => usize::MAX,
    }
}
