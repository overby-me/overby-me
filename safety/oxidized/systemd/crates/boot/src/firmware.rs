//! Calls of the firmware that several modules need, with the types of this library. In C each is a line with a cast.

use alloc::borrow::ToOwned;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::ops::Deref;
use core::ptr::{self, NonNull};

use crate::device_path_util::{DevicePath, DevicePathBuf};
use crate::efi::*;
use crate::efi_string::{CStr16, CString16};
use crate::runtime::{BS, RT, ST};

/// # Safety
///
/// The firmware has a `Self` for this GUID.
pub unsafe trait Protocol {
    const GUID: EFI_GUID;
}

/// An interface of the firmware, a table of functions with a GUID. It dereferences to the table.
pub struct Interface<P>(NonNull<P>, PhantomData<*mut P>);

impl<P> Clone for Interface<P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P> Copy for Interface<P> {}

impl<P> PartialEq for Interface<P> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<P> Interface<P> {
    /// # Safety
    ///
    /// `p` is NULL or an interface of the firmware, which stays there as long as it is used.
    pub unsafe fn new(p: *mut P) -> Option<Self> {
        NonNull::new(p).map(|p| Self(p, PhantomData))
    }

    /// What its functions take as `This`.
    pub fn as_ptr(self) -> *mut P {
        self.0.as_ptr()
    }
}

impl<P> Deref for Interface<P> {
    type Target = P;

    fn deref(&self) -> &P {
        // SAFETY: it is there, see new(). The reference is for one expression, like those of BS() and the others.
        unsafe { self.0.as_ref() }
    }
}

/// `LocateProtocol()`: the first one there is.
pub fn locate_protocol<P: Protocol>() -> Result<Interface<P>> {
    let mut p = ptr::null_mut();
    // SAFETY: there is a place for the result.
    unsafe { (BS().LocateProtocol)(&P::GUID, ptr::null(), &raw mut p) }.ok()?;
    // SAFETY: the trait says that its type is right.
    unsafe { Interface::new(p.cast()) }.ok_or(EFI_NOT_FOUND)
}

/// `HandleProtocol()`: the one of this handle.
pub fn handle_protocol<P: Protocol>(handle: EFI_HANDLE) -> Result<Interface<P>> {
    let mut p = ptr::null_mut();
    // SAFETY: there is a place for the result, and the firmware checks the handle.
    unsafe { (BS().HandleProtocol)(handle, &P::GUID, &raw mut p) }.ok()?;
    // SAFETY: the trait says that its type is right.
    unsafe { Interface::new(p.cast()) }.ok_or(EFI_NOT_FOUND)
}

/// The device path of a handle, as a copy: the firmware may change its own at any call.
pub fn handle_device_path(handle: EFI_HANDLE) -> Result<DevicePathBuf> {
    let mut p = ptr::null_mut();
    // SAFETY: as in handle_protocol().
    unsafe {
        (BS().HandleProtocol)(
            handle,
            &crate::proto::device_path::EFI_DEVICE_PATH_PROTOCOL_GUID,
            &raw mut p,
        )
    }
    .ok()?;
    // SAFETY: that is what the firmware has for this GUID.
    unsafe { DevicePath::from_ptr(p) }
        .map(ToOwned::to_owned)
        .ok_or(EFI_INVALID_PARAMETER)
}

/// `LocateHandleBuffer()` for the handles with this protocol.
pub fn locate_handles<P: Protocol>() -> Result<Vec<EFI_HANDLE>> {
    locate_handle_buffer(ByProtocol, Some(&P::GUID))
}

pub fn locate_all_handles() -> Result<Vec<EFI_HANDLE>> {
    locate_handle_buffer(AllHandles, None)
}

fn locate_handle_buffer(
    search_type: EFI_LOCATE_SEARCH_TYPE,
    protocol: Option<&EFI_GUID>,
) -> Result<Vec<EFI_HANDLE>> {
    let (mut n, mut buffer) = (0, ptr::null_mut());
    // SAFETY: there are places for the results.
    unsafe {
        (BS().LocateHandleBuffer)(
            search_type,
            protocol.map_or(ptr::null(), ptr::from_ref),
            ptr::null(),
            &raw mut n,
            &raw mut buffer,
        )
    }
    .ok()?;
    if buffer.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: the firmware has allocated and filled it.
    let handles = unsafe { core::slice::from_raw_parts(buffer, n) }.to_vec();
    // SAFETY: we have a copy.
    unsafe { free_pool(buffer) };
    Ok(handles)
}

/// `LocateDevicePath()`: the handle with this protocol whose path is the longest part of `path` that there is, and what is left of `path`.
pub fn locate_device_path<'a>(
    protocol: &EFI_GUID,
    path: &'a DevicePath,
) -> Result<(EFI_HANDLE, &'a DevicePath)> {
    let (mut rest, mut handle) = (path.as_ptr(), EFI_HANDLE::NULL);
    // SAFETY: there are places for the results, and the path has an end.
    unsafe { (BS().LocateDevicePath)(protocol, &raw mut rest, &raw mut handle) }.ok()?;
    let at = (rest as usize)
        .checked_sub(path.as_ptr() as usize)
        .ok_or(EFI_INVALID_PARAMETER)?;
    Ok((handle, path.tail(at).ok_or(EFI_INVALID_PARAMETER)?))
}

/// Frees what the firmware has allocated for us.
///
/// # Safety
/// `p` is NULL or from the pool, and nobody uses it any more.
pub unsafe fn free_pool<T>(p: *mut T) {
    if !p.is_null() {
        // SAFETY: passed on to the caller.
        unsafe { (BS().FreePool)(p.cast()) };
    }
}

/// Takes over a string that the firmware has allocated.
///
/// # Safety
///
/// `p` is NULL or a string from the pool, that nobody else uses.
pub unsafe fn take_pool_string(p: *mut u16) -> Option<CString16> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller promises it.
    let s = unsafe { CStr16::from_ptr(p) }.to_cstring16();
    // SAFETY: we have a copy.
    unsafe { free_pool(p) };
    Some(s)
}

pub fn stall(microseconds: usize) {
    // SAFETY: it only waits.
    unsafe { (BS().Stall)(microseconds) };
}

/// The handle of an image that LoadImage() has loaded. It is unloaded when it goes away.
pub struct Image(EFI_HANDLE);

impl Image {
    pub fn handle(&self) -> EFI_HANDLE {
        self.0
    }

    /// Leaves it loaded.
    pub fn leak(mut self) {
        self.0 = EFI_HANDLE::NULL;
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the firmware checks the handle.
            unsafe { (BS().UnloadImage)(self.0) };
        }
    }
}

/// `LoadImage()`: from `source` if there is one, otherwise from `path`.
pub fn load_image(
    boot_policy: bool,
    parent: EFI_HANDLE,
    path: &DevicePath,
    source: Option<&[u8]>,
) -> Result<Image> {
    let mut image = EFI_HANDLE::NULL;
    let (buffer, size) = source.map_or((ptr::null(), 0), |s| (s.as_ptr(), s.len()));
    // SAFETY: there is a place for the result, and the firmware only reads the rest.
    let status = unsafe {
        (BS().LoadImage)(
            boot_policy.into(),
            parent,
            path.as_ptr(),
            buffer.cast(),
            size,
            &raw mut image,
        )
    };
    // An image that is not trusted has a handle too. It is unloaded.
    let image = Image(image);
    status.ok()?;
    Ok(image)
}

/// Returns when the program does.
pub fn start_image(image: EFI_HANDLE) -> EFI_STATUS {
    // SAFETY: the firmware checks the handle, and we are not interested in what the program says beyond its status.
    unsafe { (BS().StartImage)(image, ptr::null_mut(), ptr::null_mut()) }
}

/// Does not return if the firmware is able to do it.
pub fn reset_system(kind: EFI_RESET_TYPE) {
    // SAFETY: without data there is nothing to go wrong.
    unsafe { (RT().ResetSystem)(kind, EFI_SUCCESS, 0, ptr::null()) };
}

/// # Safety
///
/// `table` is what a user of `guid` expects, and stays there.
pub unsafe fn install_configuration_table(guid: &EFI_GUID, table: *mut c_void) -> Result {
    // SAFETY: the caller promises it.
    unsafe { (BS().InstallConfigurationTable)(guid, table) }.ok()
}

pub fn firmware_vendor() -> CString16 {
    let p = ST().FirmwareVendor;
    if p.is_null() {
        return CString16::new();
    }
    // SAFETY: the specification says that it is a string.
    unsafe { CStr16::from_ptr(p) }.to_cstring16()
}

/// Two numbers in one, `(262, 2)`.
pub fn version_parts(revision: u32) -> (u32, u32) {
    (revision >> 16, revision & 0xffff)
}
