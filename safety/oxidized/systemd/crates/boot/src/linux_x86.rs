//! `src/boot/linux_x86.c`: starts a kernel through the EFI handover protocol, for those before 5.8. They do not ask the firmware for their
//! initrd, but find it in the structure that boot loaders for BIOS fill in (<https://docs.kernel.org/arch/x86/boot.html>).

use core::mem::offset_of;

use crate::efi::*;
use crate::efi_log::log_wait;
use crate::efi_string::CStr16;
use crate::runtime::system_table;
use crate::util::{POINTER_TO_PHYSICAL_ADDRESS, xmalloc_pages};

const KERNEL_SECTOR_SIZE: usize = 512;
const BOOT_FLAG_MAGIC: u16 = 0xAA55;
/// "HdrS"
const SETUP_MAGIC: u32 = 0x53726448;
const SETUP_VERSION_2_11: u16 = 0x20b;
const SETUP_VERSION_2_12: u16 = 0x20c;
const CMDLINE_PTR_MAX: u64 = 0xA0000;

const XLF_CAN_BE_LOADED_ABOVE_4G: u16 = 1 << 1;
const XLF_EFI_HANDOVER_64: u16 = 1 << 3;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct SetupHeader {
    setup_sects: u8,
    root_flags: u16,
    syssize: u32,
    ram_size: u16,
    vid_mode: u16,
    root_dev: u16,
    boot_flag: u16,
    /// This and the next are one field in the documentation: a jump over the header.
    jump: u8,
    setup_size: u8,
    header: u32,
    version: u16,
    realmode_swtch: u32,
    start_sys_seg: u16,
    kernel_version: u16,
    type_of_loader: u8,
    loadflags: u8,
    setup_move_size: u16,
    code32_start: u32,
    ramdisk_image: u32,
    ramdisk_size: u32,
    bootsect_kludge: u32,
    heap_end_ptr: u16,
    ext_loader_ver: u8,
    ext_loader_type: u8,
    cmd_line_ptr: u32,
    initrd_addr_max: u32,
    kernel_alignment: u32,
    relocatable_kernel: u8,
    min_alignment: u8,
    xloadflags: u16,
    cmdline_size: u32,
    hardware_subarch: u32,
    hardware_subarch_data: u64,
    payload_offset: u32,
    payload_length: u32,
    setup_data: u64,
    pref_address: u64,
    init_size: u32,
    handover_offset: u32,
}

/// The first page of a kernel, and what it is given when it starts. Only a few fields matter here.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct BootParams {
    pad: [u8; 192],
    ext_ramdisk_image: u32,
    ext_ramdisk_size: u32,
    ext_cmd_line_ptr: u32,
    pad2: [u8; 293],
    hdr: SetupHeader,
    pad3: [u8; 3480],
}

const _: () = assert!(
    offset_of!(BootParams, ext_ramdisk_image) == 0x0C0
        && offset_of!(BootParams, hdr) == 0x1F1
        && offset_of!(BootParams, hdr) + offset_of!(SetupHeader, header) == 0x202
        && size_of::<BootParams>() == EFI_PAGE_SIZE,
    "a field is not where the documentation says"
);

impl BootParams {
    fn from_bytes(bytes: &[u8; EFI_PAGE_SIZE]) -> Self {
        // SAFETY: they have the same size, and every field may have any value.
        unsafe { bytes.as_ptr().cast::<Self>().read_unaligned() }
    }
}

type handover_f = unsafe extern "sysv64" fn(
    parent: EFI_HANDLE,
    table: *mut EFI_SYSTEM_TABLE,
    params: *mut BootParams,
);

/// Where the kernel begins behind the setup code, and where it takes over from the firmware. Both are offsets in the file.
fn handover_offsets(hdr: &SetupHeader, size: usize) -> Option<(usize, usize)> {
    let start = (usize::from(hdr.setup_sects) + 1) * KERNEL_SECTOR_SIZE;
    // The part for 64 bit systems comes one sector later.
    let entry = (start + KERNEL_SECTOR_SIZE).checked_add(hdr.handover_offset as usize)?;
    (entry < size).then_some((start, entry))
}

/// The part of the header that this kernel has: it ends where the jump over it leads to. The rest is zero.
fn copy_setup_header(image: &[u8; EFI_PAGE_SIZE]) -> BootParams {
    let image_params = BootParams::from_bytes(image);
    let start = offset_of!(BootParams, hdr);
    let len = offset_of!(SetupHeader, header) + usize::from(image_params.hdr.setup_size);
    let len = len.min(size_of::<SetupHeader>());
    let mut bytes = [0; EFI_PAGE_SIZE];
    bytes[start..start + len].copy_from_slice(&image[start..start + len]);
    let mut params = BootParams::from_bytes(&bytes);
    params.hdr.type_of_loader = 0xff;
    // The documentation says that 0 stands for 4.
    if params.hdr.setup_sects == 0 {
        params.hdr.setup_sects = 4;
    }
    params
}

/// Does not return if everything goes well. `kernel_size_in_memory` can be 0 if it is not known.
pub fn linux_exec_efi_handover(
    parent: EFI_HANDLE,
    cmdline: Option<&CStr16>,
    kernel: &[u8],
    initrd: &[u8],
    kernel_size_in_memory: usize,
) -> Result {
    let image = kernel.first_chunk().ok_or(EFI_LOAD_ERROR)?;
    let image_params = BootParams::from_bytes(image);
    let hdr = &image_params.hdr;
    let (header, boot_flag, version) = (hdr.header, hdr.boot_flag, hdr.version);
    let unsupported = |message: &str| Err(log_error_synthetic!(EFI_UNSUPPORTED, "{message}"));
    if header != SETUP_MAGIC || boot_flag != BOOT_FLAG_MAGIC {
        return unsupported("Unsupported kernel image.");
    }
    if version < SETUP_VERSION_2_11 {
        return unsupported("Kernel too old.");
    }
    if hdr.relocatable_kernel == 0 {
        return unsupported("Kernel is not relocatable.");
    }
    // Version 2.11 can have the protocol as well, but does not say so.
    let has_flags = version >= SETUP_VERSION_2_12;
    let xloadflags = hdr.xloadflags;
    if has_flags && xloadflags & XLF_EFI_HANDOVER_64 == 0 {
        return unsupported("Kernel does not support EFI handover protocol.");
    }
    let can_4g = has_flags && xloadflags & XLF_CAN_BE_LOADED_ABOVE_4G != 0;

    let mut boot_params = copy_setup_header(image);
    let size = kernel.len().max(kernel_size_in_memory);
    let (start, entry) = handover_offsets(&boot_params.hdr, size).ok_or_else(|| {
        log_error_synthetic!(
            EFI_LOAD_ERROR,
            "The entry point is not in the kernel image."
        )
    })?;

    let above_4g = |data: &[u8]| {
        POINTER_TO_PHYSICAL_ADDRESS(data.as_ptr()) + data.len() as u64 > u32::MAX.into()
    };
    let allocate = |kind, memory_type, size, max| {
        xmalloc_pages(kind, memory_type, EFI_SIZE_TO_PAGES(size), max)
            .map_err(|err| log_error_status!(err, "Failed to allocate memory for the kernel"))
    };

    // The 32 bit address of the kernel has no high half. New kernels do not care, but old ones fail, even those that can be above 4 GiB. The
    // kernel can also need more memory than there is in the file, which has to be zero.
    let linux_relocated;
    let linux_buffer = if above_4g(kernel) || size > kernel.len() {
        let mut pages = allocate(AllocateMaxAddress, EfiLoaderCode, size, u32::MAX.into())?;
        let (data, rest) = pages.as_mut_slice().split_at_mut(kernel.len());
        data.copy_from_slice(kernel);
        rest.fill(0);
        linux_relocated = pages;
        linux_relocated.as_ptr().cast_const()
    } else {
        kernel.as_ptr()
    };

    let initrd_relocated;
    let initrd_address = if initrd.is_empty() {
        0
    } else if !can_4g && above_4g(initrd) {
        let max = u32::MAX.into();
        let mut pages = allocate(AllocateMaxAddress, EfiLoaderData, initrd.len(), max)?;
        pages.as_mut_slice()[..initrd.len()].copy_from_slice(initrd);
        initrd_relocated = pages;
        initrd_relocated.addr()
    } else {
        POINTER_TO_PHYSICAL_ADDRESS(initrd.as_ptr())
    };

    let kind = if can_4g {
        AllocateAnyPages
    } else {
        AllocateMaxAddress
    };
    let boot_params_page = allocate(kind, EfiLoaderData, EFI_PAGE_SIZE, u32::MAX.into())?;

    let _cmdline_pages = if let Some(cmdline) = cmdline {
        let len = cmdline.len().min(image_params.hdr.cmdline_size as usize);
        let mut pages = allocate(kind, EfiLoaderData, len + 1, CMDLINE_PTR_MAX)?;
        let place = &mut pages.as_mut_slice()[..=len];
        for (c, unit) in place.iter_mut().zip(cmdline.iter()) {
            *c = u8::try_from(*unit)
                .ok()
                .filter(|c| *c <= 0x7e)
                .unwrap_or(b' ');
        }
        place[len] = 0;
        (boot_params.hdr.cmd_line_ptr, boot_params.ext_cmd_line_ptr) = halves(pages.addr());
        Some(pages)
    } else {
        None
    };

    (boot_params.hdr.ramdisk_image, boot_params.ext_ramdisk_image) = halves(initrd_address);
    (boot_params.hdr.ramdisk_size, boot_params.ext_ramdisk_size) = halves(initrd.len() as u64);

    log_wait();
    // Old kernels need this, new ones seem to ignore it.
    let start = linux_buffer.wrapping_add(start);
    boot_params.hdr.code32_start = halves(POINTER_TO_PHYSICAL_ADDRESS(start)).0;
    let params = boot_params_page.as_ptr().cast::<BootParams>();
    // SAFETY: just allocated, a whole page.
    unsafe { params.write(boot_params) };
    let entry = linux_buffer.wrapping_add(entry);
    // SAFETY: the header says that such a function is there, and that is in the kernel.
    let handover = unsafe { core::mem::transmute::<*const u8, handover_f>(entry) };
    // SAFETY: what it takes, and all of it stays if it returns.
    unsafe { handover(parent, system_table(), params) };
    Err(EFI_LOAD_ERROR)
}

/// The low and the high 32 bits.
fn halves(n: u64) -> (u32, u32) {
    (n as u32, (n >> 32) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_header() {
        let mut image = [0x11; EFI_PAGE_SIZE];
        // The header ends 3 bytes behind the field with the signature, thus in the middle of the version.
        image[0x201] = 5;
        let params = copy_setup_header(&image);
        assert_eq!(params.pad, [0; 192]);
        assert_eq!({ params.hdr.header }, 0x11111111);
        assert_eq!({ params.hdr.version }, 0x0011);
        assert_eq!({ params.hdr.realmode_swtch }, 0);
        assert_eq!({ params.hdr.handover_offset }, 0);
        assert_eq!(params.hdr.type_of_loader, 0xff);
        assert_eq!(params.hdr.setup_sects, 0x11);

        // Longer than what we know
        image[0x201] = 0xff;
        image[0x1f1] = 0;
        let params = copy_setup_header(&image);
        assert_eq!({ params.hdr.handover_offset }, 0x11111111);
        assert_eq!(params.pad3, [0; 3480]);
        assert_eq!(params.hdr.setup_sects, 4);
    }

    #[test]
    fn entry_point() {
        let mut params = copy_setup_header(&[0; EFI_PAGE_SIZE]);
        params.hdr.handover_offset = 0x190;
        let start = 5 * 512;
        let entry = start + 512 + 0x190;
        assert_eq!(
            handover_offsets(&params.hdr, entry + 1),
            Some((start, entry))
        );
        assert_eq!(handover_offsets(&params.hdr, entry), None);
        params.hdr.handover_offset = u32::MAX;
        assert_eq!(handover_offsets(&params.hdr, 1 << 20), None);
    }
}
