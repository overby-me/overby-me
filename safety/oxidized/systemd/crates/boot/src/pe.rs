//! `src/boot/pe.c`: the headers and sections of PE files (<https://learn.microsoft.com/en-us/windows/win32/debug/pe-format>), and what is
//! special in kernels and unified kernel images.
//!
//! What was read from a file is a buffer that has everything at its place in the file. What the firmware has loaded has it at its place in
//! memory, only the headers are at the same. Both are a slice here. Upstream passes the address of the latter as `validate_base`.

use alloc::vec;
use alloc::vec::Vec;

use crate::chid::{
    DEVICE_TYPE_DEVICETREE, DEVICE_TYPE_UEFI_FW, Device, chid_match, device_get_compatible,
    device_get_fwid,
};
use crate::devicetree::{
    devicetree_match, devicetree_match_by_compatible, firmware_devicetree_exists,
};
use crate::efi::*;
use crate::efi_firmware::efi_firmware_match_by_fwid;
use crate::efi_log::{LOG_DEBUG, LOG_ERR};
use crate::proto::file_io::File;

/// Flags in the characteristics of a section that has code
pub const PE_CODE: u32 = 0x00000020;
pub const PE_EXECUTE: u32 = 0x20000000;

const IMAGE_DLLCHARACTERISTICS_NX_COMPAT: u16 = 0x0100;

#[cfg(target_arch = "x86")]
const TARGET_MACHINE_TYPE: u16 = 0x014c;
#[cfg(target_arch = "x86_64")]
const TARGET_MACHINE_TYPE: u16 = 0x8664;
#[cfg(target_arch = "aarch64")]
const TARGET_MACHINE_TYPE: u16 = 0xaa64;

/// What runs on the same processor, but not in this firmware.
const TARGET_MACHINE_TYPE_COMPATIBILITY: u16 = if cfg!(target_arch = "x86") { 0x8664 } else { 0 };

const OPTHDR32_MAGIC: u16 = 0x10b;
const OPTHDR64_MAGIC: u16 = 0x20b;

const DOS_HEADER_SIZE: usize = 64;
/// The magic number and the COFF header, which the optional header follows.
const OPTIONAL_HEADER_OFFSET: usize = 4 + 20;
/// The largest that there is: that of PE32+ with 16 data directories.
const OPTIONAL_HEADER_SIZE: usize = 112 + 16 * 8;
const PE_HEADER_SIZE: usize = OPTIONAL_HEADER_OFFSET + OPTIONAL_HEADER_SIZE;
const SECTION_HEADER_SIZE: usize = 40;

const SECTION_TABLE_BYTES_MAX: usize = 16 * 1024 * 1024;

const BASE_RELOCATION_TABLE_DATA_DIRECTORY_ENTRY: usize = 5;

/// One entry of the section table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeSectionHeader {
    /// With NUL bytes behind it if it is shorter
    pub Name: [u8; 8],
    pub VirtualSize: u32,
    pub VirtualAddress: u32,
    pub SizeOfRawData: u32,
    pub PointerToRawData: u32,
    pub PointerToRelocations: u32,
    pub Characteristics: u32,
}

/// Where a section is. This was checked: the memory is inside of the image, and nothing overflows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeSectionVector {
    pub memory_size: usize,
    /// Relative to the beginning of the image
    pub memory_offset: usize,
    /// How much there is to read. `memory_size` can be larger, the rest is zero.
    pub file_size: u64,
    pub file_offset: u64,
}

impl PeSectionVector {
    /// `PE_SECTION_VECTOR_IS_SET()`
    pub fn is_set(&self) -> bool {
        self.memory_size != 0
    }

    /// The contents, if the image was loaded. None if there is no such section.
    pub fn data<'a>(&self, image: &'a [u8]) -> Option<&'a [u8]> {
        if !self.is_set() {
            return None;
        }
        image.get(self.memory_offset..)?.get(..self.memory_size)
    }
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

/// The headers, checked.
struct PeHeader {
    /// Where they are in the file
    offset: usize,
    machine: u16,
    number_of_sections: usize,
    size_of_optional_header: usize,
    address_of_entry_point: u32,
    section_alignment: u32,
    major_image_version: u16,
    size_of_image: usize,
    dll_characteristics: u16,
    base_relocation_table_size: u32,
}

/// Where the PE header is.
fn verify_dos(dos: &[u8; DOS_HEADER_SIZE]) -> Option<usize> {
    let offset = usize::try_from(u32_at(dos, 60)).ok()?;
    (dos.starts_with(b"MZ")
        && offset >= DOS_HEADER_SIZE
        && offset.checked_add(PE_HEADER_SIZE).is_some())
    .then_some(offset)
}

fn verify_pe(
    offset: usize,
    pe: &[u8; PE_HEADER_SIZE],
    allow_compatibility: bool,
) -> Option<PeHeader> {
    let machine = u16_at(pe, 4);
    let size_of_optional_header = usize::from(u16_at(pe, 20));
    let (_, optional) = pe.split_at(OPTIONAL_HEADER_OFFSET);
    let magic = u16_at(optional, 0);
    let directories = match magic {
        OPTHDR32_MAGIC => 96,
        OPTHDR64_MAGIC => 112,
        _ => return None,
    };
    let base_relocation = directories + BASE_RELOCATION_TABLE_DATA_DIRECTORY_ENTRY * 8;
    let h = PeHeader {
        offset,
        machine,
        number_of_sections: u16_at(pe, 6).into(),
        size_of_optional_header,
        address_of_entry_point: u32_at(optional, 16),
        section_alignment: u32_at(optional, 32),
        major_image_version: u16_at(optional, 44),
        size_of_image: u32_at(optional, 56) as usize,
        dll_characteristics: u16_at(optional, 70),
        base_relocation_table_size: u32_at(optional, base_relocation + 4),
    };
    let known = machine == TARGET_MACHINE_TYPE
        || allow_compatibility && machine == TARGET_MACHINE_TYPE_COMPATIBILITY;
    // The header has to be long enough for all that is read above, and to say that it has these data directories.
    let n_directories = u32_at(optional, directories - 4) as usize;
    (pe.starts_with(b"PE\0\0")
        && known
        && h.number_of_sections > 0
        && size_of_optional_header >= base_relocation + 8
        && n_directories > BASE_RELOCATION_TABLE_DATA_DIRECTORY_ENTRY
        && offset
            .checked_add(OPTIONAL_HEADER_OFFSET + size_of_optional_header)
            .is_some())
    .then_some(h)
}

impl PeHeader {
    fn section_table_offset(&self) -> usize {
        self.offset + OPTIONAL_HEADER_OFFSET + self.size_of_optional_header
    }

    fn section_table_size(&self) -> usize {
        self.number_of_sections * SECTION_HEADER_SIZE
    }
}

fn pe_headers_from_base(base: &[u8], allow_compatibility: bool) -> Result<PeHeader> {
    let header = || {
        let offset = verify_dos(base.first_chunk()?)?;
        verify_pe(
            offset,
            base.get(offset..)?.first_chunk()?,
            allow_compatibility,
        )
    };
    header().ok_or(EFI_LOAD_ERROR)
}

/// None if it is not completely in there.
fn section_table<'a>(base: &'a [u8], pe: &PeHeader) -> Option<&'a [u8]> {
    base.get(pe.section_table_offset()..)?
        .get(..pe.section_table_size())
}

fn parse_section_table(table: &[u8]) -> Vec<PeSectionHeader> {
    table
        .as_chunks::<SECTION_HEADER_SIZE>()
        .0
        .iter()
        .map(|h| PeSectionHeader {
            Name: h.first_chunk().copied().unwrap_or_default(),
            VirtualSize: u32_at(h, 8),
            VirtualAddress: u32_at(h, 12),
            SizeOfRawData: u32_at(h, 16),
            PointerToRawData: u32_at(h, 20),
            PointerToRelocations: u32_at(h, 24),
            Characteristics: u32_at(h, 36),
        })
        .collect()
}

/// At most eight characters count, there is no room for more in the header.
fn pe_section_name_equal(name: &[u8; 8], other: &str) -> bool {
    let end = name.iter().position(|c| *c == 0).unwrap_or(8);
    let other = other.as_bytes();
    name[..end] == other[..other.len().min(8)]
}

fn pe_use_this_dtb(dtb: &[u8], device: Option<(&[u8], &Device)>, section_nb: usize) -> bool {
    match devicetree_match(dtb) {
        Ok(()) => return true,
        Err(EFI_UNSUPPORTED) => {}
        Err(_) => return false,
    }
    // The firmware has no device tree, then the hardware IDs say what it is.
    let Some(compatible) = device.and_then(|(hwids, d)| device_get_compatible(hwids, d)) else {
        return false;
    };
    let r = devicetree_match_by_compatible(dtb, compatible);
    if r == Err(EFI_INVALID_PARAMETER) {
        log_error!("Found bad DT blob in PE section {section_nb}");
    }
    r.is_ok()
}

fn pe_use_this_firmware(efifw: &[u8], device: Option<(&[u8], &Device)>, section_nb: usize) -> bool {
    let Some(fwid) = device.and_then(|(hwids, d)| device_get_fwid(hwids, d)) else {
        return false;
    };
    let r = efi_firmware_match_by_fwid(efifw, fwid);
    if r == Err(EFI_INVALID_PARAMETER) {
        log_error!("Found bad efifw blob in PE section {section_nb}");
    }
    r.is_ok()
}

/// Whether contents are for a device, in the section with this number.
type UseThis = fn(&[u8], Option<(&[u8], &Device)>, usize) -> bool;

/// Finds the sections with these names. The first one that is valid counts, and of .dtbauto and .efifw the first that is for this machine.
/// What is not found stays as it is.
fn pe_locate_sections_internal(
    section_table: &[PeSectionHeader],
    section_names: &[&str],
    image: Option<&[u8]>,
    size_in_memory: usize,
    device: Option<(&[u8], &Device)>,
    sections: &mut [PeSectionVector],
) {
    for (name, vector) in section_names.iter().zip(sections) {
        for (nb, j) in section_table.iter().enumerate() {
            if !pe_section_name_equal(&j.Name, name) {
                continue;
            }
            // Sections that are too large to exist are ignored, and those that are not inside of the image.
            let [raw, raw_size, virtual_, virtual_size] = [
                j.PointerToRawData,
                j.SizeOfRawData,
                j.VirtualAddress,
                j.VirtualSize,
            ]
            .map(|n| n as usize);
            if raw.checked_add(raw_size).is_none()
                || virtual_
                    .checked_add(virtual_size)
                    .is_none_or(|end| end > size_in_memory)
            {
                continue;
            }

            let special: Option<UseThis> = match *name {
                ".dtbauto" => Some(pe_use_this_dtb),
                ".efifw" => Some(pe_use_this_firmware),
                _ => None,
            };
            if let Some(use_this) = special {
                // They have to be in memory for this.
                let Some(image) = image else { break };
                let data = image.get(virtual_..).and_then(|i| i.get(..virtual_size));
                if !data.is_some_and(|data| use_this(data, device, nb)) {
                    continue;
                }
            }

            *vector = PeSectionVector {
                memory_size: virtual_size,
                memory_offset: virtual_,
                // One is a multiple of the alignment of the file, the other can have zeros that are not in the file.
                file_size: j.SizeOfRawData.min(j.VirtualSize).into(),
                file_offset: j.PointerToRawData.into(),
            };
            break;
        }
    }
}

fn pe_locate_sections(
    section_table: &[PeSectionHeader],
    section_names: &[&str],
    image: Option<&[u8]>,
    size_in_memory: usize,
    sections: &mut [PeSectionVector],
) {
    let locate =
        |names: &[&str], device: Option<(&[u8], &Device)>, sections: &mut [PeSectionVector]| {
            pe_locate_sections_internal(
                section_table,
                names,
                image,
                size_in_memory,
                device,
                sections,
            );
        };
    let special = |n: &&str| [".dtbauto", ".efifw"].contains(n);
    let mut device = None;
    if section_names.iter().any(special)
        && let Some(image) = image
    {
        // These are chosen with the table of hardware IDs in the image.
        let mut hwids_section = [PeSectionVector::default()];
        locate(&[".hwids"], None, &mut hwids_section);
        if let Some(hwids) = hwids_section[0].data(image) {
            let mut try_type = |device_type, message: &str| match chid_match(hwids, device_type) {
                Ok(d) => {
                    locate(section_names, Some((hwids, &d)), sections);
                    Some((hwids, d))
                }
                Err(err) => {
                    let level = if err == EFI_NOT_FOUND {
                        LOG_DEBUG
                    } else {
                        LOG_ERR
                    };
                    log_full_status!(level, err, "{message}");
                    None
                }
            };
            if !firmware_devicetree_exists() {
                try_type(
                    DEVICE_TYPE_DEVICETREE,
                    "HWID matching failed, no DT blob will be selected",
                );
            }
            device = try_type(DEVICE_TYPE_UEFI_FW, "No UEFI FW will be selected");
        }
    }
    let device = device.as_ref().map(|(hwids, d)| (*hwids, d));
    locate(section_names, device, sections);
}

/// A 64 bit kernel can have another entry point for 32 bit firmware, in the section .compat.
fn get_compatibility_entry_address(base: &[u8], pe: &PeHeader) -> Option<u32> {
    let section_table = parse_section_table(section_table(base, pe)?);
    let mut vector = [PeSectionVector::default()];
    pe_locate_sections(
        &section_table,
        &[".compat"],
        Some(base),
        pe.size_of_image,
        &mut vector,
    );
    let mut data = vector[0].data(base)?;
    // Records of a type, a size, and here a machine and the entry point. Upstream wants them at an even address, which is no difference for
    // a packed structure.
    while let Some(record) = data.first_chunk::<8>() {
        let size = usize::from(record[1]);
        if record[0] == 0 || size == 0 || size > data.len() {
            return None;
        }
        if record[0] == 1 && size >= record.len() && u16_at(record, 2) == TARGET_MACHINE_TYPE {
            return Some(u32_at(record, 4));
        }
        data = &data[size..];
    }
    None
}

/// What it takes to start a kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeKernelInfo {
    /// 0 if it is not for this machine, but has the other one.
    pub entry_point: u32,
    /// For another kind of firmware. 0 if there is none.
    pub compat_entry_point: u32,
    pub size_in_memory: usize,
    pub section_alignment: u32,
}

/// `EFI_UNSUPPORTED` for a kernel that is too old to ask for its initrd with `LINUX_INITRD_MEDIA_GUID`.
pub fn pe_kernel_info(base: &[u8]) -> Result<PeKernelInfo> {
    let pe = pe_headers_from_base(base, true)?;
    let size_in_memory = pe.size_of_image;

    let mut section_alignment = pe.section_alignment;
    if !section_alignment.is_power_of_two() {
        log_warning!(
            "PE SectionAlignment {section_alignment} is not a power of 2, falling back to page alignment."
        );
        section_alignment = EFI_PAGE_SIZE as u32;
    }

    // That came with version 1.0 of the kernel's stub.
    if pe.major_image_version < 1 {
        return Err(EFI_UNSUPPORTED);
    }

    let (entry_point, compat_entry_point) = if pe.machine == TARGET_MACHINE_TYPE {
        (pe.address_of_entry_point, 0)
    } else {
        let address = get_compatibility_entry_address(base, &pe).filter(|a| *a != 0);
        (0, address.ok_or(EFI_UNSUPPORTED)?)
    };
    // Somebody is going to jump there.
    if entry_point.max(compat_entry_point) as usize >= size_in_memory {
        return Err(EFI_LOAD_ERROR);
    }
    Ok(PeKernelInfo {
        entry_point,
        compat_entry_point,
        size_in_memory,
        section_alignment,
    })
}

/// We expect that kernels have no relocations. Should that change we have to apply them, but until then nobody could test it.
pub fn pe_kernel_check_no_relocation(base: &[u8]) -> Result {
    let pe = pe_headers_from_base(base, true)?;
    if pe.base_relocation_table_size != 0 {
        return Err(log_error_synthetic!(
            EFI_LOAD_ERROR,
            "Inner kernel image contains base relocations, which we do not support."
        ));
    }
    Ok(())
}

pub fn pe_kernel_check_nx_compat(base: &[u8]) -> bool {
    pe_headers_from_base(base, true)
        .is_ok_and(|pe| pe.dll_characteristics & IMAGE_DLLCHARACTERISTICS_NX_COMPAT != 0)
}

/// The sections, and the size of the image in memory.
pub fn pe_section_table_from_base(base: &[u8]) -> Result<(Vec<PeSectionHeader>, usize)> {
    let pe = pe_headers_from_base(base, false)?;
    if pe.section_table_size() > SECTION_TABLE_BYTES_MAX {
        return Err(EFI_OUT_OF_RESOURCES);
    }
    let table = section_table(base, &pe).ok_or(EFI_LOAD_ERROR)?;
    Ok((parse_section_table(table), pe.size_of_image))
}

/// Finds sections in an image that was loaded. The result is in the order of `section_names`, see [`PeSectionVector::is_set`].
pub fn pe_memory_locate_sections(
    image: &[u8],
    section_names: &[&str],
) -> Result<Vec<PeSectionVector>> {
    let (section_table, size_in_memory) = pe_section_table_from_base(image)?;
    let mut sections = vec![PeSectionVector::default(); section_names.len()];
    pe_locate_sections(
        &section_table,
        section_names,
        Some(image),
        size_in_memory,
        &mut sections,
    );
    Ok(sections)
}

/// The same as [`pe_section_table_from_base`] for a file, of which only the headers are read.
pub fn pe_section_table_from_file(handle: &File) -> Result<(Vec<PeSectionHeader>, usize)> {
    let read = |buffer: &mut [u8]| match handle.read(buffer)? == buffer.len() {
        true => Ok(()),
        false => Err(EFI_LOAD_ERROR),
    };
    let mut dos = [0; DOS_HEADER_SIZE];
    read(&mut dos)?;
    let offset = verify_dos(&dos).ok_or(EFI_LOAD_ERROR)?;

    handle.set_position(offset as u64)?;
    let mut pe = [0; PE_HEADER_SIZE];
    read(&mut pe)?;
    let pe = verify_pe(offset, &pe, false).ok_or(EFI_LOAD_ERROR)?;
    if pe.section_table_size() > SECTION_TABLE_BYTES_MAX {
        return Err(EFI_OUT_OF_RESOURCES);
    }

    handle.set_position(pe.section_table_offset() as u64)?;
    let mut table = vec![0; pe.section_table_size()];
    read(&mut table)?;
    Ok((parse_section_table(&table), pe.size_of_image))
}

/// The sections of one profile: from its .profile to the next one. None is the base profile, what comes before the first .profile.
fn pe_section_table_find_profile(
    section_table: &[PeSectionHeader],
    profile: Option<u32>,
) -> Option<&[PeSectionHeader]> {
    let is_profile = |h: &PeSectionHeader| pe_section_name_equal(&h.Name, ".profile");
    let mut starts = (0..section_table.len()).filter(|i| is_profile(&section_table[*i]));
    let start = match profile {
        None => 0,
        Some(n) => starts.nth(n as usize)?,
    };
    let end = starts.next().unwrap_or(section_table.len());
    Some(&section_table[start..end])
}

/// Finds sections of a profile. Those that are found replace what is in `sections`, so that the base profile can come first and another one
/// afterwards. Give the image if it was loaded, without it no .dtbauto and .efifw are found.
///
/// `EFI_NOT_FOUND` if there is no such profile.
pub fn pe_locate_profile_sections(
    section_table: &[PeSectionHeader],
    section_names: &[&str],
    profile: Option<u32>,
    image: Option<&[u8]>,
    size_in_memory: usize,
    sections: &mut [PeSectionVector],
) -> Result {
    let table = pe_section_table_find_profile(section_table, profile).ok_or(EFI_NOT_FOUND)?;
    pe_locate_sections(table, section_names, image, size_in_memory, sections);
    Ok(())
}

#[cfg(test)]
#[path = "tests/pe.rs"]
pub(crate) mod tests;
