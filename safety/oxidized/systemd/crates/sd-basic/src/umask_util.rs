use nix::sys::stat::{Mode, umask};

/// Sets the umask until dropped, upstream's `WITH_UMASK()`. It belongs to the whole process.
pub struct UmaskGuard(Mode);

impl UmaskGuard {
    pub fn new(mask: libc::mode_t) -> Self {
        Self(umask(Mode::from_bits_truncate(mask)))
    }

    /// The umask from before.
    pub fn saved(&self) -> libc::mode_t {
        self.0.bits()
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        umask(self.0);
    }
}

#[cfg(test)]
#[path = "tests/umask_util.rs"]
mod tests;
