//! `src/boot/devicetree.c`

use alloc::vec::Vec;
use core::ffi::{CStr, c_void};

use crate::efi::*;
use crate::efi_string::CStr16;
use crate::firmware::{install_configuration_table, locate_protocol};
use crate::memory_util::is_aligned;
use crate::proto::dt_fixup::*;
use crate::proto::file_io::{EFI_FILE_MODE_READ, EFI_FILE_READ_ONLY, File};
use crate::util::{Pages, find_configuration_table, get_file_info, xmalloc_pages};

/// The size of the header of version 1, below which nothing is a device tree.
const FDT_V1_SIZE: u64 = 7 * 4;
/// Of the current header
const FDT_HEADER_SIZE: usize = 10 * 4;
const FDT_MAGIC: u32 = 0xd00dfeed;

const FDT_BEGIN_NODE: u32 = 1;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;

/// The device trees that were installed for a kernel, one after the other. That of the firmware comes back when this goes away.
#[derive(Default)]
pub struct devicetree_state {
    /// The last one is in use. The others may be, since somebody could have taken their address.
    pages: Vec<Pages>,
    /// What the firmware had before the first of them. NULL if it had none.
    orig: Option<*mut c_void>,
}

/// `devicetree_cleanup()`
impl Drop for devicetree_state {
    fn drop(&mut self) {
        // SAFETY: that is what the firmware had.
        let restore = |orig| unsafe { install_configuration_table(&EFI_DTB_TABLE_GUID, orig) };
        if self.orig.is_some_and(|orig| restore(orig).is_err()) {
            // Then ours stays in use.
            core::mem::take(&mut self.pages)
                .into_iter()
                .for_each(core::mem::forget);
        }
    }
}

fn devicetree_allocate(size: usize) -> Result<Pages> {
    xmalloc_pages(
        AllocateAnyPages,
        EfiACPIReclaimMemory,
        EFI_SIZE_TO_PAGES(size),
        0,
    )
}

/// Lets the firmware add what it knows, if it has a protocol for this.
fn devicetree_fixup(pages: Pages, len: usize) -> Result<Pages> {
    let Ok(fixup) = locate_protocol::<EFI_DT_FIXUP_PROTOCOL>() else {
        return Ok(pages);
    };
    let run = |pages: &Pages| {
        let mut size = pages.n_pages() * EFI_PAGE_SIZE;
        // SAFETY: there are as many bytes, and they are ours.
        let status = unsafe {
            (fixup.Fixup)(
                fixup.as_ptr(),
                pages.as_ptr().cast(),
                &raw mut size,
                EFI_DT_APPLY_FIXUPS | EFI_DT_RESERVE_MEMORY,
            )
        };
        (status, size)
    };
    let (status, size) = run(&pages);
    if status != EFI_BUFFER_TOO_SMALL {
        return status.ok().map(|()| pages);
    }
    let mut larger = devicetree_allocate(size.max(len))?;
    larger.as_mut_slice()[..len].copy_from_slice(&pages.as_slice()[..len]);
    run(&larger).0.ok().map(|()| larger)
}

/// Puts the first `len` bytes of `pages` into the place of what is there.
fn install(state: &mut devicetree_state, pages: Pages, len: usize) -> Result {
    let pages = devicetree_fixup(pages, len)?;
    let before = find_configuration_table(&EFI_DTB_TABLE_GUID);
    // SAFETY: it is a device tree as far as that was checked, and stays as long as `state` does.
    unsafe { install_configuration_table(&EFI_DTB_TABLE_GUID, pages.as_ptr().cast()) }?;
    state.orig.get_or_insert(before);
    state.pages.push(pages);
    Ok(())
}

pub fn devicetree_install(state: &mut devicetree_state, root_dir: &File, name: &CStr16) -> Result {
    let handle = root_dir.open(name, EFI_FILE_MODE_READ, EFI_FILE_READ_ONLY)?;
    let size = get_file_info(&handle)?.FileSize();
    if !(FDT_V1_SIZE..=32 * 1024 * 1024).contains(&size) {
        return Err(EFI_INVALID_PARAMETER);
    }
    let len = usize::try_from(size).map_err(|_e| EFI_INVALID_PARAMETER)?;

    let mut pages = devicetree_allocate(len)?;
    let len = handle.read(&mut pages.as_mut_slice()[..len])?;
    install(state, pages, len)
}

/// Bytes of `blob` as big-endian words, those that are complete.
fn words(blob: &[u8]) -> impl Iterator<Item = u32> + Clone + '_ {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_be_bytes(*w))
}

/// The first string of the property "compatible" of the root node.
pub fn devicetree_get_compatible(dtb: &[u8]) -> Option<&[u8]> {
    let mut header = words(dtb.get(..FDT_HEADER_SIZE)?);
    let mut field = || header.next();
    let (magic, total_size, struct_off, strings_off) = (field()?, field()?, field()?, field()?);
    let (_mem_rsv_map, _version, _last_comp_version, _boot_cpuid) =
        (field()?, field()?, field()?, field()?);
    let (strings_size, struct_size) = (field()?, field()?);
    if magic != FDT_MAGIC {
        return None;
    }
    let range = |offset: u32, size: u32| {
        let end = offset.checked_add(size).filter(|e| *e <= total_size)?;
        dtb.get(offset as usize..end as usize)
    };
    let strings = range(strings_off, strings_size)?;
    if !struct_off.is_multiple_of(4)
        || !struct_size.is_multiple_of(4)
        || struct_off.checked_add(struct_size)? > strings_off
    {
        return None;
    }
    let structure = range(struct_off, struct_size)?;
    let cursor: Vec<u32> = words(structure).collect();

    let mut i = 0;
    while i < cursor.len() {
        match cursor[i] {
            // Only the root node counts, and it has no name.
            FDT_BEGIN_NODE => {
                i += 1;
                if cursor.get(i) != Some(&0) {
                    return None;
                }
            }
            FDT_NOP => {}
            FDT_PROP => {
                // The length, the name, and at least one word, since a string always has a NUL.
                if i + 3 >= cursor.len() {
                    return None;
                }
                let (len, name) = (cursor[i + 1] as usize, cursor[i + 2] as usize);
                i += 3;
                let is_compatible = strings
                    .get(name..)
                    .is_some_and(|s| s.starts_with(b"compatible\0"));
                if is_compatible {
                    let value = structure.get(i * 4..)?.get(..len)?;
                    if value.last() != Some(&0) {
                        return None;
                    }
                    return CStr::from_bytes_until_nul(value).ok().map(CStr::to_bytes);
                }
                // The loop goes on behind the value.
                i += len.div_ceil(4);
                continue;
            }
            _ => return None,
        }
        i += 1;
    }
    None
}

pub fn firmware_devicetree_exists() -> bool {
    !find_configuration_table(&EFI_DTB_TABLE_GUID).is_null()
}

/// Whether the device tree of the firmware and that of the image are for the same device. That is the first "compatible" string of each, the
/// others can be the SoC.
///
/// `EFI_UNSUPPORTED` if the firmware has none that can be compared.
pub fn devicetree_match(uki_dtb: &[u8]) -> Result {
    let fw_dtb = find_configuration_table(&EFI_DTB_TABLE_GUID).cast::<u8>();
    if fw_dtb.is_null() || !fw_dtb.addr().is_multiple_of(4) {
        return Err(EFI_UNSUPPORTED);
    }
    // SAFETY: a table for this GUID begins with a header.
    let header = unsafe { core::slice::from_raw_parts(fw_dtb, FDT_HEADER_SIZE) };
    let mut fields = words(header);
    let (magic, size) = (fields.next(), fields.next().unwrap_or(0) as usize);
    if magic != Some(FDT_MAGIC) || size < FDT_HEADER_SIZE {
        return Err(EFI_UNSUPPORTED);
    }
    // SAFETY: the header says how long it is.
    let fw_dtb = unsafe { core::slice::from_raw_parts(fw_dtb, size) };
    let compat = devicetree_get_compatible(fw_dtb).ok_or(EFI_UNSUPPORTED)?;
    devicetree_match_by_compatible(uki_dtb, compat)
}

/// `EFI_NOT_FOUND` if it is for another device, `EFI_INVALID_PARAMETER` if it is bad.
pub fn devicetree_match_by_compatible(uki_dtb: &[u8], compat: &[u8]) -> Result {
    // Upstream refuses this as well, and the kernel could not use it.
    if !is_aligned(uki_dtb, 4) {
        return Err(EFI_INVALID_PARAMETER);
    }
    let total_size = words(uki_dtb).nth(1).ok_or(EFI_INVALID_PARAMETER)?;
    if uki_dtb.len() < FDT_HEADER_SIZE || uki_dtb.len() < total_size as usize {
        return Err(EFI_INVALID_PARAMETER);
    }
    let dt_compat = devicetree_get_compatible(uki_dtb).ok_or(EFI_INVALID_PARAMETER)?;
    if dt_compat == compat {
        Ok(())
    } else {
        Err(EFI_NOT_FOUND)
    }
}

pub fn devicetree_install_from_memory(state: &mut devicetree_state, dtb: &[u8]) -> Result {
    let mut pages = devicetree_allocate(dtb.len())?;
    pages.as_mut_slice()[..dtb.len()].copy_from_slice(dtb);
    install(state, pages, dtb.len())
}

#[cfg(test)]
#[path = "tests/devicetree.rs"]
pub(crate) mod tests;
