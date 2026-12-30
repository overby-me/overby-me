//! Requests for `ioctl()` that know what goes with them. Whoever defines one says so, and nobody can pass it something else then.

use std::marker::PhantomData;
use std::os::fd::{AsRawFd, BorrowedFd};

use crate::{Errno, Result};

/// Takes the address of a `T`.
pub struct PointerRequest<T>(libc::Ioctl, PhantomData<fn(&mut T)>);

impl<T> Clone for PointerRequest<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for PointerRequest<T> {}

impl<T> PointerRequest<T> {
    /// # Safety
    /// The kernel reads and writes no more than a `T`, which is valid with whatever it writes. If there are addresses in it, whoever
    /// makes one takes care that they are right.
    pub const unsafe fn new(request: libc::Ioctl) -> Self {
        Self(request, PhantomData)
    }
}

pub fn ioctl_ptr<T>(fd: BorrowedFd, request: PointerRequest<T>, arg: &mut T) -> Result<i32> {
    // SAFETY: this is the type for it, as the request says, and nobody else has the reference.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request.0, std::ptr::from_mut(arg)) })
}

/// Takes a number, or nothing.
#[derive(Clone, Copy)]
pub struct NumberRequest(libc::Ioctl);

impl NumberRequest {
    /// # Safety
    /// The kernel does not take the argument for an address.
    pub const unsafe fn new(request: libc::Ioctl) -> Self {
        Self(request)
    }
}

pub fn ioctl_arg(fd: BorrowedFd, request: NumberRequest, arg: libc::c_ulong) -> Result<i32> {
    // SAFETY: this request takes no address.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request.0, arg) })
}
