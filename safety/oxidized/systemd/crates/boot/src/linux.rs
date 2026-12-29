//! `src/boot/linux.c`: starts a kernel through the entry point of its PE file. The command line is in `EFI_LOADED_IMAGE_PROTOCOL`, and the
//! kernel asks the firmware for its initrd. Linux 5.8 and newer can do that.

use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;

use crate::device_path_util::{DevicePath, DevicePathBuf, node};
use crate::efi::*;
use crate::efi_log::log_wait;
use crate::efi_string::CStr16;
use crate::firmware::{Interface, load_image, locate_protocol, start_image};
use crate::initrd::initrd_register;
use crate::pe::*;
use crate::proto::device_path::{HARDWARE_DEVICE_PATH, HW_MEMMAP_DP};
use crate::proto::loaded_image::{EFI_IMAGE_ENTRY_POINT, EFI_LOADED_IMAGE_PROTOCOL, LoadedImage};
use crate::proto::memory_attribute::*;
use crate::runtime::system_table;
use crate::secure_boot::*;
use crate::shim::{shim_loaded, shim_loader_available};
use crate::util::{POINTER_TO_PHYSICAL_ADDRESS, xmalloc_aligned_pages};

/// `KERNEL_FILE_PATH`: where in memory the kernel is.
fn kernel_file_path(kernel: &[u8]) -> Result<DevicePathBuf> {
    let start = POINTER_TO_PHYSICAL_ADDRESS(kernel.as_ptr());
    // The specification does not say whether this is the last byte or the one behind it. EDK2 has the last one.
    let end = start + (kernel.len() as u64).saturating_sub(1);
    let data = [
        &EfiLoaderData.to_le_bytes()[..],
        &start.to_le_bytes(),
        &end.to_le_bytes(),
    ]
    .concat();
    DevicePathBuf::from_nodes(&[&node(HARDWARE_DEVICE_PATH, HW_MEMMAP_DP, &data)?])
}

struct ValidationContext<'a> {
    kernel: &'a [u8],
    device_path: *const c_void,
}

/// Lets the firmware load the kernel, which was already verified as a part of the image that it is in, and nothing else.
unsafe fn validate_payload(
    ctx: *const c_void,
    device_path: *const c_void,
    file_buffer: Option<&[u8]>,
) -> bool {
    // SAFETY: load_via_boot_services() has passed it.
    let payload = unsafe { &*ctx.cast::<ValidationContext<'_>>() };
    // The older protocol has no buffer. The path is enough, since nobody else has this one.
    device_path == payload.device_path && file_buffer.is_none_or(|b| ptr::eq(b, payload.kernel))
}

/// Runs the code at an offset in an image.
///
/// # Safety
///
/// `base` is where the image is, and `entry_point` is an offset of its entry point.
unsafe fn call_entry_point(base: *const u8, entry_point: u32, image: EFI_HANDLE) -> EFI_STATUS {
    let entry = base.wrapping_add(entry_point as usize);
    // SAFETY: the caller promises it.
    let entry = unsafe { core::mem::transmute::<*const u8, EFI_IMAGE_ENTRY_POINT>(entry) };
    // SAFETY: as above.
    unsafe { entry(image, system_table()) }
}

fn load_via_boot_services(
    parent: EFI_HANDLE,
    compat_entry_point: u32,
    cmdline: Option<&CStr16>,
    kernel: &[u8],
    initrd: &[u8],
    kernel_file_path: &DevicePath,
) -> Result {
    let payload = ValidationContext {
        kernel,
        device_path: kernel_file_path.as_ptr(),
    };
    // shim before version 16 does not know that the kernel was verified, if it has started us itself.
    let needs_override = !shim_loader_available();
    if needs_override {
        // SAFETY: the context is what the function takes, and stays until the end of this function.
        unsafe { install_security_override(validate_payload, (&raw const payload).cast()) };
    }
    let kernel_image = load_image(false, parent, kernel_file_path, Some(kernel));
    if needs_override {
        uninstall_security_override();
    }
    let kernel_image = kernel_image
        .map_err(|_e| log_error_status!(EFI_LOAD_ERROR, "Error loading inner kernel with shim"))?;

    let loaded_image = LoadedImage::of(kernel_image.handle()).map_err(|_e| {
        log_error_status!(
            EFI_LOAD_ERROR,
            "Error getting kernel image from protocol from shim"
        )
    })?;
    if let Some(cmdline) = cmdline {
        // SAFETY: the caller has it for longer than the image is there.
        unsafe { loaded_image.set_load_options(cmdline) };
    }

    let _initrd = initrd_register(initrd)
        .map_err(|err| log_error_status!(err, "Error registering initrd"))?;

    log_wait();

    let mut err = start_image(kernel_image.handle());
    if err == EFI_UNSUPPORTED && compat_entry_point > 0 {
        // SAFETY: the image is still loaded, and says that this is its other entry point.
        err = unsafe {
            call_entry_point(
                loaded_image.ImageBase,
                compat_entry_point,
                kernel_image.handle(),
            )
        };
    }
    log_error_status!(err, "Error starting kernel image with shim").ok()
}

/// Sections with code that cannot be written to anymore. When this goes away they can again, and cannot be executed: EDK2 wants memory like
/// this when it is freed, it may overwrite it.
struct CleanupNxSections {
    memory_proto: Interface<EFI_MEMORY_ATTRIBUTE_PROTOCOL>,
    /// Address and size
    sections: Vec<(EFI_PHYSICAL_ADDRESS, u64)>,
}

impl CleanupNxSections {
    fn memory_mark_ro_x(&self, nx_section: (EFI_PHYSICAL_ADDRESS, u64)) -> Result {
        self.set(nx_section, EFI_MEMORY_RO)
            .map_err(|err| log_error_status!(err, "Cannot make kernel image read-only"))?;
        self.clear(nx_section, EFI_MEMORY_XP)
            .map_err(|err| log_error_status!(err, "Cannot make kernel image executable"))
    }

    fn memory_mark_rw_nx(&self, nx_section: (EFI_PHYSICAL_ADDRESS, u64)) -> Result {
        self.set(nx_section, EFI_MEMORY_XP)
            .map_err(|err| log_error_status!(err, "Cannot make kernel image non-executable"))?;
        self.clear(nx_section, EFI_MEMORY_RO)
            .map_err(|err| log_error_status!(err, "Cannot make kernel image writable"))
    }

    fn set(&self, (base, length): (EFI_PHYSICAL_ADDRESS, u64), attributes: u64) -> Result {
        let proto = self.memory_proto;
        // SAFETY: the memory is ours, and nobody has a reference to it.
        unsafe { (proto.SetMemoryAttributes)(proto.as_ptr(), base, length, attributes) }.ok()
    }

    fn clear(&self, (base, length): (EFI_PHYSICAL_ADDRESS, u64), attributes: u64) -> Result {
        let proto = self.memory_proto;
        // SAFETY: as above.
        unsafe { (proto.ClearMemoryAttributes)(proto.as_ptr(), base, length, attributes) }.ok()
    }
}

impl Drop for CleanupNxSections {
    fn drop(&mut self) {
        for section in &self.sections {
            // It logs itself.
            let _ = self.memory_mark_rw_nx(*section);
        }
    }
}

/// Copies a section to its place, or says what is wrong with it.
fn load_section(
    h: &PeSectionHeader,
    kernel: &[u8],
    loaded_kernel: &mut [u8],
) -> core::result::Result<(), &'static str> {
    let end = |start: u32, size: u32| start.checked_add(size).map(|end| end as usize);

    if h.PointerToRelocations != 0 {
        return Err(
            "Inner kernel image contains sections with relocations, which we do not support.",
        );
    }
    if h.SizeOfRawData == 0 {
        return Ok(());
    }
    if end(h.VirtualAddress, h.SizeOfRawData)
        .ok_or("Invalid PE section, SizeOfRawData + VirtualAddress, overflows")?
        > loaded_kernel.len()
    {
        return Err("Section would write outside of memory");
    }
    if h.SizeOfRawData > h.VirtualSize {
        return Err("Invalid PE section, raw data size is greater than virtual size");
    }
    let virtual_end = end(h.VirtualAddress, h.VirtualSize)
        .ok_or("Invalid PE section, VirtualSize + VirtualAddress overflows")?;
    let place = loaded_kernel
        .get_mut(h.VirtualAddress as usize..virtual_end)
        .ok_or("Section virtual size would write outside of memory")?;
    let raw_end = end(h.PointerToRawData, h.SizeOfRawData)
        .ok_or("Invalid PE section, PointerToRawData + SizeOfRawData overflows")?;
    let raw = kernel
        .get(h.PointerToRawData as usize..raw_end)
        .ok_or("Invalid PE section, raw data extends outside of file")?;
    let (data, rest) = place.split_at_mut(raw.len());
    data.copy_from_slice(raw);
    rest.fill(0);
    Ok(())
}

/// Starts the kernel. That does not return if everything goes well.
///
/// Our own `EFI_LOADED_IMAGE_PROTOCOL` becomes that of the kernel, as in GRUB. One made by ourselves would not do: firmware may have a larger
/// structure of its own around it.
///
/// Without a command line the kernel gets none. In upstream it gets our own options then, even if those were refused.
pub fn linux_exec(
    parent_image: EFI_HANDLE,
    cmdline: Option<&CStr16>,
    kernel: &[u8],
    initrd: &[u8],
) -> Result {
    let info = match pe_kernel_info(kernel) {
        #[cfg(target_arch = "x86_64")]
        Err(EFI_UNSUPPORTED) => {
            // Too old to ask for its initrd. Upstream has 0 here, but the kernel can need more memory than there is in the file.
            let size = pe_section_table_from_base(kernel).map_or(0, |(_, size)| size);
            return crate::linux_x86::linux_exec_efi_handover(
                parent_image,
                cmdline,
                kernel,
                initrd,
                size,
            );
        }
        r => r.map_err(|err| log_error_status!(err, "Bad kernel image"))?,
    };

    let parent_loaded_image = LoadedImage::of(parent_image)
        .map_err(|err| log_error_status!(err, "Cannot get parent loaded image"))?;
    let kernel_file_path = kernel_file_path(kernel)?;

    // shim since version 16 has a LoadImage() of its own. It knows the hashes of the sections of images that it has verified, so it loads the
    // kernel even if the kernel itself is not signed by anybody the firmware trusts, but still looks whether it was revoked.
    if secure_boot_enabled()
        && (shim_loader_available() || shim_loaded() && security_override_available())
    {
        return load_via_boot_services(
            parent_image,
            info.compat_entry_point,
            cmdline,
            kernel,
            initrd,
            &kernel_file_path,
        );
    }

    pe_kernel_check_no_relocation(kernel)?;

    // Firmware begins to insist on memory that can either be written to or executed. The kernel has to say that it works like that, see
    // https://microsoft.github.io/mu/WhatAndWhy/enhancedmemoryprotection/.
    let memory_proto = if pe_kernel_check_nx_compat(kernel) {
        locate_protocol::<EFI_MEMORY_ATTRIBUTE_PROTOCOL>()
            .inspect_err(|err| {
                log_debug_synthetic!(
                    *err,
                    "No EFI_MEMORY_ATTRIBUTE_PROTOCOL found, skipping NX_COMPAT support."
                );
            })
            .ok()
    } else {
        None
    };

    let (headers, _) = pe_section_table_from_base(kernel)
        .map_err(|err| log_error_status!(err, "Cannot read sections"))?;

    // On other processors the alignment can be more than a page. A kernel that does not have it copies itself, and may find no memory for that.
    let mut loaded_kernel = xmalloc_aligned_pages(
        AllocateAnyPages,
        EfiLoaderCode,
        EFI_SIZE_TO_PAGES(info.size_in_memory),
        info.section_alignment as usize,
        0,
    )
    .map_err(|err| log_error_status!(err, "Failed to allocate memory for the kernel"))?;
    let base = loaded_kernel.as_ptr();
    let memory = &mut loaded_kernel.as_mut_slice()[..info.size_in_memory];
    for h in &headers {
        load_section(h, kernel, memory)
            .map_err(|message| log_error_synthetic!(EFI_LOAD_ERROR, "{message}"))?;
    }

    // Afterwards, not section by section as in upstream: with sections that overlap that would write to memory that is read-only by then.
    let _nx_restore = match memory_proto {
        Some(memory_proto) => Some(mark_code_sections(memory_proto, &headers, base)?),
        None => None,
    };

    let original: EFI_LOADED_IMAGE_PROTOCOL = *parent_loaded_image;
    let (options, options_size) = match cmdline {
        Some(c) => (
            c.as_ptr().cast(),
            u32::try_from(c.size()).map_err(|_e| EFI_INVALID_PARAMETER)?,
        ),
        None => (ptr::null(), 0),
    };
    parent_loaded_image.change(|i| {
        i.FilePath = kernel_file_path.as_ptr();
        i.ImageBase = base;
        i.ImageSize = info.size_in_memory as u64;
        i.LoadOptions = options;
        i.LoadOptionsSize = options_size;
    });

    // What it points to now is gone when this function returns.
    let restore = || parent_loaded_image.change(|i| *i = original);
    let _initrd = initrd_register(initrd).map_err(|err| {
        restore();
        log_error_status!(err, "Error registering initrd")
    })?;

    log_wait();

    let entry_point = info.entry_point.max(info.compat_entry_point);
    let err = if entry_point > 0 {
        // SAFETY: the kernel is there with all its sections, and pe_kernel_info() has looked whether this is inside of it.
        unsafe { call_entry_point(base, entry_point, parent_image) }
    } else {
        EFI_SUCCESS
    };
    restore();
    log_error_status!(err, "Error starting kernel image").ok()
}

/// Makes the sections with code read-only and executable, until the result goes away.
fn mark_code_sections(
    memory_proto: Interface<EFI_MEMORY_ATTRIBUTE_PROTOCOL>,
    headers: &[PeSectionHeader],
    base: *const u8,
) -> Result<CleanupNxSections> {
    let mut nx_restore = CleanupNxSections {
        memory_proto,
        sections: Vec::new(),
    };
    for h in headers {
        if h.SizeOfRawData == 0 || h.Characteristics & (PE_CODE | PE_EXECUTE) == 0 {
            continue;
        }
        let section = (
            POINTER_TO_PHYSICAL_ADDRESS(base) + u64::from(h.VirtualAddress),
            h.VirtualSize.into(),
        );
        // First, in case that only a part of it works.
        nx_restore.sections.push(section);
        nx_restore.memory_mark_ro_x(section)?;
    }
    Ok(nx_restore)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections() {
        let kernel: Vec<u8> = (0..100).collect();
        let load = |va, vsize, raw, raw_size, relocations| {
            let h = PeSectionHeader {
                VirtualAddress: va,
                VirtualSize: vsize,
                PointerToRawData: raw,
                SizeOfRawData: raw_size,
                PointerToRelocations: relocations,
                ..Default::default()
            };
            let mut memory = [0xff; 50];
            load_section(&h, &kernel, &mut memory).map(|()| memory)
        };
        let memory = load(10, 30, 60, 20, 0).unwrap();
        assert!(memory[..10].iter().all(|b| *b == 0xff));
        assert_eq!(memory[10..30], kernel[60..80]);
        assert_eq!(memory[30..40], [0; 10]);
        assert!(memory[40..].iter().all(|b| *b == 0xff));
        // Up to the end of both
        assert!(load(30, 20, 80, 20, 0).is_ok());
        // Without contents nothing happens, not even with a bad address.
        assert_eq!(load(u32::MAX, 5, 0, 0, 0), Ok([0xff; 50]));

        for (h, message) in [
            ((0, 5, 0, 5, 1), "with relocations"),
            ((u32::MAX, 5, 0, 5, 0), "VirtualAddress, overflows"),
            ((46, 5, 0, 5, 0), "Section would write"),
            ((0, 4, 0, 5, 0), "greater than virtual size"),
            ((40, u32::MAX, 0, 5, 0), "VirtualSize + "),
            ((40, 11, 0, 5, 0), "Section virtual size"),
            ((0, 5, u32::MAX, 5, 0), "PointerToRawData + "),
            ((0, 5, 96, 5, 0), "outside of file"),
        ] {
            let r = load(h.0, h.1, h.2, h.3, h.4);
            assert!(r.is_err_and(|m| m.contains(message)), "{message}");
        }
    }
}
