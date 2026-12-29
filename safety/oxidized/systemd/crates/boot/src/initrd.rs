//! `src/boot/initrd.c`: hands an initrd to the kernel, which asks the firmware for the file with a certain device path.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr;

use crate::device_path_util::{DEVICE_PATH_END_NODE, DevicePath};
use crate::efi::*;
use crate::firmware::{Protocol, handle_protocol, locate_device_path};
use crate::memory_util::ALIGN4;
use crate::proto::device_path::*;
use crate::proto::load_file::{EFI_LOAD_FILE_PROTOCOL, EFI_LOAD_FILE2_PROTOCOL};
use crate::runtime::BS;
use crate::util::{Pages, xmalloc_initrd_pages};

pub const LINUX_INITRD_MEDIA_GUID: EFI_GUID = EFI_GUID::new(
    0x5568e427,
    0x68fc,
    0x4f3d,
    [0xac, 0x74, 0xca, 0x55, 0x52, 0x31, 0xcc, 0x68],
);

/// `LINUX_INITRD_MEDIA_GUID` as a node, and the end. See drivers/firmware/efi/libstub/efi-stub-helper.c of Linux.
static EFI_INITRD_DEVICE_PATH: [u8; 24] = {
    let mut path = [0; 24];
    let bytes = [
        MEDIA_DEVICE_PATH,
        MEDIA_VENDOR_DP,
        20,
        0,
        0x27,
        0xe4,
        0x68,
        0x55,
        0xfc,
        0x68,
        0x3d,
        0x4f,
    ];
    let mut i = 0;
    while i < 24 {
        path[i] = match i {
            0..12 => bytes[i],
            12..20 => LINUX_INITRD_MEDIA_GUID.Data4[i - 12],
            _ => DEVICE_PATH_END_NODE[i - 20],
        };
        i += 1;
    }
    path
};

// Functions with any number of arguments take addresses, which constants do not have.
static DEVICE_PATH_GUID: EFI_GUID = EFI_DEVICE_PATH_PROTOCOL_GUID;
static LOAD_FILE2_GUID: EFI_GUID = <EFI_LOAD_FILE2_PROTOCOL as Protocol>::GUID;

fn initrd_device_path() -> Result<&'static DevicePath> {
    DevicePath::from_bytes(&EFI_INITRD_DEVICE_PATH).ok_or(EFI_INVALID_PARAMETER)
}

/// The protocol comes first, so that a pointer to it is one to this.
#[repr(C)]
struct initrd_loader {
    load_file: EFI_LOAD_FILE_PROTOCOL,
    data: *const u8,
    len: usize,
}

unsafe extern "efiapi" fn initrd_load_file(
    this: *mut EFI_LOAD_FILE_PROTOCOL,
    file_path: *const c_void,
    boot_policy: BOOLEAN,
    buffer_size: *mut usize,
    buffer: *mut c_void,
) -> EFI_STATUS {
    if this.is_null() || buffer_size.is_null() || file_path.is_null() {
        return EFI_INVALID_PARAMETER;
    }
    if boot_policy.get() {
        return EFI_UNSUPPORTED;
    }
    // SAFETY: only initrd_register() installs this function, in an `initrd_loader` that is there as long as the protocol.
    let loader = unsafe { &*this.cast::<initrd_loader>() };
    // SAFETY: the caller has passed it.
    let size = unsafe { buffer_size.read() };
    // SAFETY: as above.
    unsafe { buffer_size.write(loader.len) };
    if buffer.is_null() || size < loader.len {
        return EFI_BUFFER_TOO_SMALL;
    }
    // SAFETY: the data is there as long as the protocol, and the caller says that there is enough room.
    unsafe { ptr::copy_nonoverlapping(loader.data, buffer.cast(), loader.len) };
    EFI_SUCCESS
}

/// An initrd that the firmware knows about, until this goes away. The data has to stay longer than that.
pub struct RegisteredInitrd<'a> {
    handle: EFI_HANDLE,
    data: PhantomData<&'a [u8]>,
}

impl Drop for RegisteredInitrd<'_> {
    fn drop(&mut self) {
        // It logs itself.
        let _ = initrd_unregister(self.handle);
    }
}

/// Without an initrd nothing is registered, and what another program has registered stays.
pub fn initrd_register(initrd: &[u8]) -> Result<RegisteredInitrd<'_>> {
    let nothing = RegisteredInitrd {
        handle: EFI_HANDLE::NULL,
        data: PhantomData,
    };
    if initrd.is_empty() {
        return Ok(nothing);
    }

    // Ours takes the place of any other one. There should be at most one, but who knows.
    let mut attempt = 0;
    while unregister_previous()? {
        attempt += 1;
        if attempt >= 16 {
            return Err(log_debug_synthetic!(
                EFI_DEVICE_ERROR,
                "Unable to free LINUX_INITRD_MEDIA device path after {attempt} attempts, giving up."
            ));
        }
    }

    let loader = Box::into_raw(Box::new(initrd_loader {
        load_file: EFI_LOAD_FILE_PROTOCOL {
            LoadFile: initrd_load_file,
        },
        data: initrd.as_ptr(),
        len: initrd.len(),
    }));
    let mut handle = EFI_HANDLE::NULL;
    // SAFETY: pairs of a GUID and what belongs to it, and a NULL. Both stay until initrd_unregister().
    let status = unsafe {
        (BS().InstallMultipleProtocolInterfaces)(
            &raw mut handle,
            &raw const DEVICE_PATH_GUID,
            EFI_INITRD_DEVICE_PATH.as_ptr(),
            &raw const LOAD_FILE2_GUID,
            loader,
            ptr::null::<c_void>(),
        )
    };
    status.ok().map_err(|err| {
        // SAFETY: from into_raw(), and the firmware did not take it.
        drop(unsafe { Box::from_raw(loader) });
        log_debug_status!(err, "Failed to install new initrd device")
    })?;
    log_debug!("Installed new initrd of size {}.", initrd.len());
    Ok(RegisteredInitrd { handle, ..nothing })
}

/// Takes the device path away from an initrd of somebody else. False if there is none.
fn unregister_previous() -> Result<bool> {
    let handle = match locate_device_path(&LOAD_FILE2_GUID, initrd_device_path()?) {
        Err(EFI_NOT_FOUND) => return Ok(false),
        r => {
            r.map_err(|err| log_debug_status!(err, "Failed to locate LINUX_INITRD_MEDIA device"))?
                .0
        }
    };
    // The firmware wants the very pointer that was installed.
    let mut path = ptr::null_mut();
    // SAFETY: there is a place for the result, and the firmware checks the handle.
    unsafe { (BS().HandleProtocol)(handle, &EFI_DEVICE_PATH_PROTOCOL_GUID, &raw mut path) }
        .ok()
        .map_err(|err| {
            log_debug_status!(
                err,
                "Failed to acquire DevicePath protocol on LINUX_INITRD_MEDIA device"
            )
        })?;
    // The handle stays, with its other protocol: its owner may not like it if that goes away. We assume that the path can be taken.
    // SAFETY: a pair of a GUID and what belongs to it, and a NULL.
    unsafe {
        (BS().UninstallMultipleProtocolInterfaces)(
            handle,
            &raw const DEVICE_PATH_GUID,
            path,
            ptr::null::<c_void>(),
        )
    }
    .ok()
    .map_err(|err| {
        log_debug_status!(err, "Unable to release DevicePath protocol from old handle")
    })?;
    log_debug!("Successfully unregistered previous LINUX_INITRD_MEDIA device.");
    Ok(true)
}

fn initrd_unregister(handle: EFI_HANDLE) -> Result {
    if handle.is_null() {
        return Ok(());
    }
    let loader = handle_protocol::<EFI_LOAD_FILE2_PROTOCOL>(handle).map_err(|err| {
        log_debug_status!(
            err,
            "Failed to acquire LoadFile2 protocol on our own initrd handle"
        )
    })?;

    // One after the other: somebody may have taken the path, but the rest is ours.
    // SAFETY: a pair of a GUID and what belongs to it, and a NULL.
    unsafe {
        (BS().UninstallMultipleProtocolInterfaces)(
            handle,
            &raw const DEVICE_PATH_GUID,
            EFI_INITRD_DEVICE_PATH.as_ptr(),
            ptr::null::<c_void>(),
        )
    };
    // The handle goes away with its last protocol.
    // SAFETY: as above.
    unsafe {
        (BS().UninstallMultipleProtocolInterfaces)(
            handle,
            &raw const LOAD_FILE2_GUID,
            loader.as_ptr(),
            ptr::null::<c_void>(),
        )
    }
    .ok()
    .map_err(|err| {
        log_debug_status!(
            err,
            "Failed to uninstall LoadFile2 protocol from our own initrd handle"
        )
    })?;
    // SAFETY: from initrd_register(), and the firmware does not have it anymore.
    drop(unsafe { Box::from_raw(loader.as_ptr().cast::<initrd_loader>()) });
    Ok(())
}

/// The initrd that somebody has registered before us, so that ours can have it in it.
pub fn initrd_read_previous() -> Result<Vec<u8>> {
    let (handle, rest) = locate_device_path(&LOAD_FILE2_GUID, initrd_device_path()?)?;
    let protocol = handle_protocol::<EFI_LOAD_FILE2_PROTOCOL>(handle)?;
    let load = |size: &mut usize, buffer: *mut u8| {
        let this = protocol.as_ptr().cast::<EFI_LOAD_FILE_PROTOCOL>();
        // SAFETY: the buffer is NULL or has this size.
        unsafe { (protocol.0.LoadFile)(this, rest.as_ptr(), false.into(), size, buffer.cast()) }
    };

    let mut size = 0;
    match load(&mut size, ptr::null_mut()) {
        EFI_BUFFER_TOO_SMALL => {}
        // Without a buffer that can only be an empty file.
        EFI_SUCCESS => size = 0,
        err => return Err(err),
    }
    if size == 0 {
        return Err(EFI_NOT_FOUND);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_e| EFI_OUT_OF_RESOURCES)?;
    data.resize(size, 0);
    load(&mut size, data.as_mut_ptr()).ok()?;
    data.truncate(size);
    Ok(data)
}

/// Puts initrds together, each padded to 4 bytes, and says how long the result is.
pub fn combine_initrds(initrds: &[&[u8]]) -> Result<(Pages, usize)> {
    let mut size = 0usize;
    for initrd in initrds {
        size = size
            .checked_add(ALIGN4(initrd.len()))
            .ok_or(EFI_OUT_OF_RESOURCES)?;
    }
    let mut pages = xmalloc_initrd_pages(size)?;
    let mut rest = &mut pages.as_mut_slice()[..size];
    for initrd in initrds {
        let (place, next) = rest.split_at_mut(ALIGN4(initrd.len()));
        let (data, padding) = place.split_at_mut(initrd.len());
        data.copy_from_slice(initrd);
        padding.fill(0);
        rest = next;
    }
    Ok((pages, size))
}
