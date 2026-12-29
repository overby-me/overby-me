//! `src/boot/smbios.c`: what the firmware or the host of a virtual machine says about the machine.
//!
//! The table is a chain of structures: a type, the length of the fixed part, a handle, more fields, and strings that end with an empty one.

use crate::efi::*;
use crate::util::{PHYSICAL_ADDRESS_TO_POINTER, find_configuration_table};

const SMBIOS_TABLE_GUID: EFI_GUID = EFI_GUID::new(
    0xeb9d2d31,
    0x2d88,
    0x11d3,
    [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
);
const SMBIOS3_TABLE_GUID: EFI_GUID = EFI_GUID::new(
    0xf2fd1544,
    0x9794,
    0x4a2c,
    [0x99, 0x2e, 0xe5, 0xbb, 0xcf, 0x20, 0xe3, 0x94],
);

const HEADER_SIZE: usize = 4;
/// Type 0, where the second byte of the extended characteristics is the last one.
const TYPE0_SIZE: usize = 20;
/// Type 1 up to the family
const TYPE1_SIZE: usize = 27;
/// Type 2 up to the serial number
const TYPE2_SIZE: usize = 8;
/// Type 11, only the number of strings
const TYPE11_SIZE: usize = 5;
/// Of the wake-up type in type 1
pub const TYPE1_WAKE_UP_TYPE_OFFSET: usize = 24;

fn find_smbios_configuration_table() -> Option<&'static [u8]> {
    let entry_point = |guid: &EFI_GUID, size: usize| {
        let p = find_configuration_table(guid).cast::<u8>();
        // SAFETY: a table with this GUID is an entry point of this size.
        (!p.is_null()).then(|| unsafe { core::slice::from_raw_parts(p, size) })
    };
    let field = |e: &[u8], at: usize, n: usize| {
        let bytes = e[at..at + n].iter().rev();
        bytes.fold(0u64, |n, b| n << 8 | u64::from(*b))
    };
    let table = |addr: u64, size: u64| {
        let p = PHYSICAL_ADDRESS_TO_POINTER(addr);
        let size = usize::try_from(size).ok().filter(|_| !p.is_null())?;
        // SAFETY: this is where the entry point says that it is. The firmware keeps it.
        Some(unsafe { core::slice::from_raw_parts(p.cast_const(), size) })
    };

    if let Some(e) = entry_point(&SMBIOS3_TABLE_GUID, 24)
        && e.starts_with(b"_SM3_")
        && usize::from(e[6]) <= e.len()
    {
        return table(field(e, 16, 8), field(e, 12, 4));
    }
    if let Some(e) = entry_point(&SMBIOS_TABLE_GUID, 31)
        && e.starts_with(b"_SM_")
        && usize::from(e[5]) <= e.len()
    {
        return table(field(e, 24, 4), field(e, 22, 2));
    }
    None
}

/// One structure with its strings. If it is from `get_smbios_table()` the rest of the table follows, since the end was not looked for.
#[derive(Clone, Copy)]
pub struct Structure<'a>(&'a [u8]);

impl<'a> Structure<'a> {
    pub fn kind(self) -> u8 {
        self.0[0]
    }

    /// The length of the fixed part, with the header.
    pub fn length(self) -> usize {
        self.0[1].into()
    }

    /// All of it, up to the NUL that ends the strings.
    pub fn bytes(self) -> &'a [u8] {
        self.0
    }

    fn strings(self) -> impl Iterator<Item = &'a [u8]> {
        Self::strings_in(&self.0[self.length()..])
    }

    fn strings_in(mut rest: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        core::iter::from_fn(move || {
            let (string, tail) = rest.split_at(rest.iter().position(|b| *b == 0)?);
            rest = &tail[1..];
            (!string.is_empty()).then_some(string)
        })
    }

    /// The string that a field at this offset is the number of.
    fn string(self, field: usize) -> Option<&'a [u8]> {
        let nr = usize::from(self.0[field]).checked_sub(1)?;
        self.strings().nth(nr)
    }
}

/// How long the structure is that `p` begins with. None if it is bad, or does not end in there.
fn smbios_structure_end(p: &[u8]) -> Option<usize> {
    let header = p.first_chunk::<HEADER_SIZE>()?;
    let length = usize::from(header[1]);
    // Upstream lets a shorter one pass, and then the strings begin in the header.
    let strings = p.get(length..).filter(|_| length >= HEADER_SIZE)?;
    // Without strings there are two NUL bytes, otherwise one behind that of the last string.
    let end = strings.windows(2).position(|w| w == [0, 0])?;
    Some(length + end + 2)
}

/// The first structure of a type. None if it is shorter than `min_size`.
fn get_smbios_table(mut table: &[u8], kind: u8, min_size: usize) -> Option<Structure<'_>> {
    loop {
        let header = table.first_chunk::<HEADER_SIZE>()?;
        // Type 127 is the end.
        if header[0] == 127 || usize::from(header[1]) > table.len() {
            return None;
        }
        if header[0] == kind {
            return (usize::from(header[1]) >= min_size).then_some(Structure(table));
        }
        table = &table[smbios_structure_end(table)?..];
    }
}

/// Calls `f` for each structure until it returns false.
pub fn smbios_foreach(f: impl FnMut(Structure<'static>) -> bool) {
    foreach(find_smbios_configuration_table().unwrap_or_default(), f);
}

pub(crate) fn foreach<'a>(mut table: &'a [u8], mut f: impl FnMut(Structure<'a>) -> bool) {
    while table.first().is_some_and(|kind| *kind != 127)
        && let Some(end) = smbios_structure_end(table)
    {
        let (structure, rest) = table.split_at(end);
        if !f(Structure(structure)) {
            return;
        }
        table = rest;
    }
}

pub fn smbios_in_hypervisor() -> bool {
    in_hypervisor(find_smbios_configuration_table().unwrap_or_default())
}

pub(crate) fn in_hypervisor(table: &[u8]) -> bool {
    get_smbios_table(table, 0, TYPE0_SIZE).is_some_and(|s| s.bytes()[19] & 1 << 4 != 0)
}

/// What comes after `name` in the first OEM string that begins like this, or in the first one behind the string that `after` is from.
///
/// The host of a virtual machine writes these. Do not use them in a confidential one, where it is not trusted.
pub fn smbios_find_oem_string(name: &[u8], after: Option<&[u8]>) -> Option<&'static [u8]> {
    find_oem_string(find_smbios_configuration_table()?, name, after)
}

pub(crate) fn find_oem_string<'a>(
    table: &'a [u8],
    name: &[u8],
    after: Option<&[u8]>,
) -> Option<&'a [u8]> {
    // Directly behind the number of strings, whatever the header says about its length, and up to as much as that leaves.
    let oem = get_smbios_table(table, 11, TYPE11_SIZE)?;
    let end = oem.0.len() + TYPE11_SIZE - oem.length();
    Structure::strings_in(&oem.0[TYPE11_SIZE..end])
        .filter_map(|s| s.strip_prefix(name))
        .find(|s| after.is_none_or(|a| s.as_ptr() > a.as_ptr()))
}

/// What the hardware IDs are made of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawSmbiosInfo<'a> {
    pub manufacturer: Option<&'a [u8]>,
    pub product_name: Option<&'a [u8]>,
    pub product_sku: Option<&'a [u8]>,
    pub family: Option<&'a [u8]>,
    pub baseboard_product: Option<&'a [u8]>,
    pub baseboard_manufacturer: Option<&'a [u8]>,
}

pub fn smbios_raw_info_populate() -> RawSmbiosInfo<'static> {
    raw_info(find_smbios_configuration_table().unwrap_or_default())
}

pub(crate) fn raw_info(table: &[u8]) -> RawSmbiosInfo<'_> {
    let type1 = get_smbios_table(table, 1, TYPE1_SIZE);
    let type2 = get_smbios_table(table, 2, TYPE2_SIZE);
    let system = |field| type1.and_then(|t| t.string(field));
    let baseboard = |field| type2.and_then(|t| t.string(field));
    RawSmbiosInfo {
        manufacturer: system(4),
        product_name: system(5),
        product_sku: system(25),
        family: system(26),
        baseboard_product: baseboard(5),
        baseboard_manufacturer: baseboard(4),
    }
}

#[cfg(test)]
#[path = "tests/smbios.rs"]
pub(crate) mod tests;
