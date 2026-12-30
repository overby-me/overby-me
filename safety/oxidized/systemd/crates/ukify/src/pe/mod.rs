//! What ukify uses of the Python module pefile 2024.8.26 by Ero Carrera (MIT, see LICENSE next to this file), rewritten from it: the headers
//! and the table of sections. The rules by which it reads broken files decide what becomes of these, so they are the same.
//!
//! Not here: what is in the data directories. pefile only looks at the imports, to find out if a section `PAGE` that can be written to and
//! executed belongs to a driver for Windows, which it does not warn of.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use crate::error::{Error, Kind, Result};
use crate::python;

const PE32: u16 = 0x10b;
const PE32_PLUS: u16 = 0x20b;

const SECTIONS_MAX: usize = 0x800;
const SIMULTANEOUS_ERRORS_MAX: usize = 3;
const SECTION_HEADER_SIZE: usize = 40;

pub const SCN_CNT_CODE: u32 = 0x20;
pub const SCN_CNT_INITIALIZED_DATA: u32 = 0x40;
pub const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
pub const SCN_MEM_READ: u32 = 0x4000_0000;
pub const SCN_MEM_WRITE: u32 = 0x8000_0000;

pub const DLLCHARACTERISTICS_NX_COMPAT: u16 = 0x100;

/// Fields of the file header, by their offset
#[derive(Clone, Copy)]
pub enum FileField {
    PointerToSymbolTable = 8,
    NumberOfSymbols = 12,
}

/// Fields of four bytes of the optional header, which are at the same offset in both formats
#[derive(Clone, Copy)]
pub enum OptionalField {
    SizeOfInitializedData = 8,
    AddressOfEntryPoint = 16,
    SectionAlignment = 32,
    FileAlignment = 36,
    SizeOfImage = 56,
    SizeOfHeaders = 60,
    CheckSum = 64,
}

const DLL_CHARACTERISTICS: usize = 70;
const NUMBER_OF_SECTIONS: usize = 2;
const SIZE_OF_OPTIONAL_HEADER: usize = 16;

/// The header of a section. Its numbers can grow beyond what the file has room for, then [`Pe::write()`] fails.
#[derive(Clone, Debug, Default)]
pub struct Section {
    /// Where the header is in the file
    pub offset: usize,
    pub name: [u8; 8],
    pub virtual_size: u64,
    pub virtual_address: u64,
    pub size_of_raw_data: u64,
    pub pointer_to_raw_data: u64,
    /// Relocations and line numbers
    rest: [u8; 12],
    pub characteristics: u32,
}

pub struct Pe {
    pub data: Vec<u8>,
    /// What has been read, in this order, with changes. All of it is written again at its offset.
    headers: Vec<(usize, Vec<u8>)>,
    file_header: usize,
    optional_header: usize,
    directories: Vec<usize>,
    /// Behind the other headers in the order of the file
    all_sections: Vec<Section>,
    /// Those that count, by their address
    order: Vec<usize>,
    pub warnings: Vec<String>,
    warned_file_alignment: bool,
    warned_section_alignment: bool,
}

fn format_error(message: &str) -> Error {
    Error::new(
        Kind::PeFormat,
        "pefile.PEFormatError",
        python::repr(message),
    )
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    data.get(at..)
        .and_then(<[u8]>::first_chunk)
        .map_or(0, |b| u16::from_le_bytes(*b))
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    data.get(at..)
        .and_then(<[u8]>::first_chunk)
        .map_or(0, |b| u32::from_le_bytes(*b))
}

/// `data[start:start + len]` of Python, which takes what is there.
pub fn clip(data: &[u8], start: u64, len: u64) -> &[u8] {
    let at = |n: u64| usize::try_from(n).map_or(data.len(), |n| n.min(data.len()));
    &data[at(start)..at(start.saturating_add(len))]
}

fn to_u32(n: u64) -> Result<u32> {
    u32::try_from(n).ok().ok_or_else(|| {
        Error::other(
            "struct.error",
            "'I' format requires 0 <= number <= 4294967295",
        )
    })
}

/// Without the zeros at the end
pub fn strip_zeros(data: &[u8]) -> &[u8] {
    let end = data.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    &data[..end]
}

/// The next multiple of `blocksize`
pub fn round_up(x: u64, blocksize: u64) -> Result<u64> {
    x.checked_next_multiple_of(blocksize).ok_or_else(|| {
        if blocksize == 0 {
            Error::other("ZeroDivisionError", "division by zero")
        } else {
            Error::other("OverflowError", "the number is too large")
        }
    })
}

impl Section {
    /// Without anything in it. A name that is longer than eight bytes is cut.
    pub fn new(offset: usize, name: &str) -> Self {
        let mut section = Self {
            offset,
            ..Self::default()
        };
        for (to, from) in section.name.iter_mut().zip(name.bytes()) {
            *to = from;
        }
        section
    }

    fn parse(offset: usize, data: &[u8; SECTION_HEADER_SIZE]) -> Self {
        let mut section = Self {
            offset,
            virtual_size: u32_at(data, 8).into(),
            virtual_address: u32_at(data, 12).into(),
            size_of_raw_data: u32_at(data, 16).into(),
            pointer_to_raw_data: u32_at(data, 20).into(),
            characteristics: u32_at(data, 36),
            ..Self::default()
        };
        section.name.copy_from_slice(&data[..8]);
        section.rest.copy_from_slice(&data[24..36]);
        section
    }

    fn pack(&self) -> Result<Vec<u8>> {
        let mut data = self.name.to_vec();
        for n in [
            self.virtual_size,
            self.virtual_address,
            self.size_of_raw_data,
            self.pointer_to_raw_data,
        ] {
            data.extend(to_u32(n)?.to_le_bytes());
        }
        data.extend(self.rest);
        data.extend(self.characteristics.to_le_bytes());
        Ok(data)
    }

    pub fn name(&self) -> Result<&str> {
        python::decode(strip_zeros(&self.name))
    }

    /// As much of the section as the file has
    pub fn size(&self) -> u64 {
        self.virtual_size.min(self.size_of_raw_data)
    }
}

impl Pe {
    pub fn open(path: impl AsRef<OsStr>) -> Result<Self> {
        let path = Path::new(path.as_ref());
        let meta = fs::metadata(path).map_err(|e| Error::io(&e, path))?;
        if meta.len() == 0 {
            return Err(format_error("The file is empty"));
        }
        let data = fs::read(path).map_err(|e| {
            Error::other(
                "Exception",
                format!(
                    "Unable to access file '{}': {}",
                    path.display(),
                    Error::io(&e, path).message
                ),
            )
        })?;
        Self::parse(data)
    }

    pub fn parse(data: Vec<u8>) -> Result<Self> {
        let mut pe = Self {
            data,
            headers: Vec::new(),
            file_header: 0,
            optional_header: 0,
            directories: Vec::new(),
            all_sections: Vec::new(),
            order: Vec::new(),
            warnings: Vec::new(),
            warned_file_alignment: false,
            warned_section_alignment: false,
        };
        let sections_offset = pe.parse_headers()?;
        pe.parse_sections(sections_offset)?;
        for i in 0..pe.order.len() {
            let pointer = pe.all_sections[pe.order[i]].pointer_to_raw_data;
            if pointer > 0 {
                pe.adjust_pointer_to_raw_data(pointer);
            }
        }
        pe.check_entry_point();
        Ok(pe)
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    /// Reads a structure of that size, which gets as many as `padding` zeros if the file ends in it.
    fn unpack(&mut self, name: &str, offset: usize, size: usize, padding: usize) -> Option<usize> {
        let mut data = clip(&self.data, offset as u64, size as u64).to_vec();
        let missing = size - data.len();
        if missing > padding {
            self.warn(format!(
                "Corrupt header \"{name}\" at file offset {offset}. Exception: 'Data length less than expected header length.'"
            ));
            return None;
        }
        data.resize(size, 0);
        self.headers.push((offset, data));
        Some(self.headers.len() - 1)
    }

    /// The same, and if that is not possible another time with zeros for what is missing, as long as there are `minimum` bytes.
    fn unpack_padded(
        &mut self,
        name: &str,
        offset: usize,
        size: usize,
        minimum: usize,
    ) -> Option<usize> {
        self.unpack(name, offset, size, 0)
            .or_else(|| self.unpack(name, offset, size, size - minimum))
    }

    /// Returns where the table of sections is.
    fn parse_headers(&mut self) -> Result<usize> {
        if self.data.len() < 64 {
            return Err(format_error(
                "Unable to read the DOS Header, possibly a truncated file.",
            ));
        }
        self.unpack("IMAGE_DOS_HEADER", 0, 64, 0);
        match u16_at(&self.data, 0) {
            0x5a4d => {}
            0x4d5a => return Err(format_error("Probably a ZM Executable (not a PE file).")),
            _ => return Err(format_error("DOS Header magic not found.")),
        }
        let nt_headers = u32_at(&self.data, 60) as usize;
        if nt_headers > self.data.len() {
            return Err(format_error(
                "Invalid e_lfanew value, probably not a PE file",
            ));
        }
        let signature = self
            .unpack("IMAGE_NT_HEADERS", nt_headers, 4, 0)
            .map_or(0, |i| u32_at(&self.headers[i].1, 0));
        if signature == 0 {
            return Err(format_error("NT Headers not found."));
        }
        let kind = match signature & 0xffff {
            0x454e => " Probably a NE file",
            0x454c => " Probably a LE file",
            0x584c => " Probably a LX file",
            0x5a56 => " Probably a TE file",
            _ => "",
        };
        if signature != 0x4550 {
            return Err(format_error(&format!(
                "Invalid NT Headers signature.{kind}"
            )));
        }
        self.file_header = self
            .unpack("IMAGE_FILE_HEADER", nt_headers + 4, 20, 0)
            .ok_or_else(|| format_error("File Header missing"))?;

        let optional_header = nt_headers + 24;
        let size = self.parse_optional_header(optional_header)?;
        self.parse_directories(optional_header + size);
        let header = &self.headers[self.file_header].1;
        Ok(optional_header + usize::from(u16_at(header, SIZE_OF_OPTIONAL_HEADER)))
    }

    /// Windows loads files without the fields at the end of this header. Returns its size.
    fn parse_optional_header(&mut self, offset: usize) -> Result<usize> {
        let mut size = 96;
        let mut header = self.unpack_padded("IMAGE_OPTIONAL_HEADER", offset, size, 69);
        if header.is_some_and(|i| u16_at(&self.headers[i].1, 0) == PE32_PLUS) {
            size = 112;
            header = self.unpack_padded("IMAGE_OPTIONAL_HEADER64", offset, size, 73);
        }
        self.optional_header = header
            .ok_or_else(|| format_error("No Optional Header found, invalid PE32 or PE32+ file."))?;
        let magic = u16_at(&self.headers[self.optional_header].1, 0);
        if !matches!(magic, PE32 | PE32_PLUS) {
            self.warn(format!("Invalid type 0x{magic:04x} in Optional Header."));
        }
        if self.optional(OptionalField::AddressOfEntryPoint)
            < self.optional(OptionalField::SizeOfHeaders)
        {
            self.warn(
                "SizeOfHeaders is smaller than AddressOfEntryPoint: this file cannot run under Windows 8.",
            );
        }
        Ok(size)
    }

    fn parse_directories(&mut self, mut offset: usize) {
        let header = &self.headers[self.optional_header].1;
        let count = u32_at(header, header.len() - 4);
        if count > 0x10 {
            self.warn(format!(
                "Suspicious NumberOfRvaAndSizes in the Optional Header. Normal values are never larger than 0x10, the value is: 0x{count:x}"
            ));
        }
        for i in 0..count & 0x7fff_ffff {
            if self.data.len() == offset {
                break;
            }
            let entry = self.unpack("IMAGE_DATA_DIRECTORY", offset, 8, 8);
            if i >= 16 {
                break;
            }
            self.directories.extend(entry);
            offset += 8;
            if i == 15 {
                break;
            }
        }
    }

    fn parse_sections(&mut self, table: usize) -> Result {
        let count = usize::from(u16_at(
            &self.headers[self.file_header].1,
            NUMBER_OF_SECTIONS,
        ));
        for i in 0..count {
            if i >= SECTIONS_MAX {
                self.warn(format!("Too many sections {count} (>={SECTIONS_MAX})"));
                break;
            }
            let offset = table + SECTION_HEADER_SIZE * i;
            let header = clip(&self.data, offset as u64, SECTION_HEADER_SIZE as u64);
            if header == [0; SECTION_HEADER_SIZE] {
                self.warn(format!("Invalid section {i}. Contents are null-bytes."));
                break;
            }
            if header.is_empty() {
                self.warn(format!(
                    "Invalid section {i}. No data in the file (is this corkami's virtsectblXP?)."
                ));
                break;
            }
            let section = header
                .first_chunk()
                .map(|header| Section::parse(offset, header))
                .ok_or_else(|| format_error("Data length less than expected header length."))?;
            let abort = self.check_section(i, &section) >= SIMULTANEOUS_ERRORS_MAX;
            let suspicious = section.characteristics & (SCN_MEM_WRITE | SCN_MEM_EXECUTE)
                == SCN_MEM_WRITE | SCN_MEM_EXECUTE;
            self.all_sections.push(section);
            if abort {
                self.warn("Too many warnings parsing section. Aborting.");
                break;
            }
            if suspicious {
                self.warn(format!(
                    "Suspicious flags set for section {i}. Both IMAGE_SCN_MEM_WRITE and IMAGE_SCN_MEM_EXECUTE are set. This might indicate a packed executable."
                ));
            }
            self.order.push(i);
        }
        self.order
            .sort_by_key(|i| self.all_sections[*i].virtual_address);
        Ok(())
    }

    /// How many things are wrong with it
    fn check_section(&mut self, i: usize, section: &Section) -> usize {
        let before = self.warnings.len();
        let mut alignment = 0;
        let size = self.data.len() as u64;
        let pointer = section.pointer_to_raw_data;
        if section.size_of_raw_data + pointer > size {
            self.warn(format!(
                "Error parsing section {i}. SizeOfRawData is larger than file."
            ));
        }
        let n = self.warnings.len();
        let adjusted = self.adjust_pointer_to_raw_data(pointer);
        alignment += self.warnings.len() - n;
        if adjusted > size {
            self.warn(format!(
                "Error parsing section {i}. PointerToRawData points beyond the end of the file."
            ));
        }
        if section.virtual_size > 0x1000_0000 {
            self.warn(format!(
                "Suspicious value found parsing section {i}. VirtualSize is extremely large > 256MiB."
            ));
        }
        let n = self.warnings.len();
        let address = self.adjust_section_alignment(section.virtual_address);
        alignment += self.warnings.len() - n;
        if address > 0x1000_0000 {
            self.warn(format!(
                "Suspicious value found parsing section {i}. VirtualAddress is beyond 0x10000000."
            ));
        }
        let file_alignment = self.optional(OptionalField::FileAlignment);
        if file_alignment != 0 && !pointer.is_multiple_of(file_alignment) {
            self.warn(format!(
                "Error parsing section {i}. PointerToRawData should normally be a multiple of FileAlignment, this might imply the file is trying to confuse tools which parse this incorrectly."
            ));
        }
        self.warnings.len() - before - alignment
    }

    /// Windows reads files in sectors of 512 bytes, whatever the alignment is.
    fn adjust_pointer_to_raw_data(&mut self, pointer: u64) -> u64 {
        let alignment = self.optional(OptionalField::FileAlignment);
        if alignment >= 0x200 && !self.warned_file_alignment && !alignment.is_power_of_two() {
            self.warn(format!(
                "If FileAlignment > 0x200 it should be a power of 2. Value: {alignment:x}"
            ));
            self.warned_file_alignment = true;
        }
        pointer & !0x1ff
    }

    fn adjust_section_alignment(&mut self, address: u64) -> u64 {
        let mut section = self.optional(OptionalField::SectionAlignment);
        let file = self.optional(OptionalField::FileAlignment);
        if section < 0x1000 {
            if file != section && !self.warned_section_alignment {
                self.warn(format!(
                    "If SectionAlignment(0x{section:x}) < 0x1000 it should equal FileAlignment(0x{file:x})"
                ));
                self.warned_section_alignment = true;
            }
            section = file;
        }
        address
            .checked_rem(section)
            .map_or(address, |r| address - r)
    }

    /// Where the data of the section really begin
    fn data_offset(&self, section: &Section) -> u64 {
        let pointer = section.pointer_to_raw_data;
        if self.optional(OptionalField::SectionAlignment) < 0x1000
            && pointer == section.virtual_address
        {
            pointer
        } else {
            pointer & !0x1ff
        }
    }

    fn check_entry_point(&mut self) {
        let entry = self.optional(OptionalField::AddressOfEntryPoint);
        let size = self.data.len() as u64;
        for i in 0..self.order.len() {
            let section = self.all_sections[self.order[i]].clone();
            let next = self
                .order
                .get(i + 1)
                .map(|n| self.all_sections[*n].virtual_address);
            let start = self.adjust_section_alignment(section.virtual_address);
            let offset = self.data_offset(&section);
            // More than there is in the file is not taken for true.
            let mut length = if size < offset + section.size_of_raw_data {
                section.virtual_size
            } else {
                section.size_of_raw_data.max(section.virtual_size)
            };
            if let Some(next) = next
                && next > section.virtual_address
                && start + length > next
            {
                length = next - start;
            }
            if (start..start + length).contains(&entry) {
                if entry - start + offset > size {
                    self.warn(format!(
                        "Possibly corrupt file. AddressOfEntryPoint lies outside the file. AddressOfEntryPoint: 0x{entry:x}"
                    ));
                }
                return;
            }
        }
        self.warn(format!(
            "AddressOfEntryPoint lies outside the sections' boundaries. AddressOfEntryPoint: 0x{entry:x}"
        ));
    }

    pub fn sections(&self) -> impl Iterator<Item = &Section> {
        self.order.iter().map(|i| &self.all_sections[*i])
    }

    pub fn section_count(&self) -> usize {
        self.order.len()
    }

    pub fn last_section(&self) -> Result<&Section> {
        self.section(self.order.len().wrapping_sub(1))
    }

    /// The one with the number `i`, by address
    pub fn section(&self, i: usize) -> Result<&Section> {
        self.order
            .get(i)
            .map(|i| &self.all_sections[*i])
            .ok_or_else(|| Error::other("IndexError", "list index out of range"))
    }

    pub fn section_mut(&mut self, i: usize) -> Option<&mut Section> {
        self.order.get(i).map(|i| &mut self.all_sections[*i])
    }

    /// `section.get_data(length)`. Without a length what is in the file.
    pub fn section_data(&self, section: &Section, length: Option<u64>) -> &[u8] {
        let start = self.data_offset(section);
        let end = (start + length.unwrap_or(section.size_of_raw_data))
            .min(section.pointer_to_raw_data + section.size_of_raw_data);
        clip(&self.data, start, end.saturating_sub(start))
    }

    /// A new last section, whose data are already there.
    pub fn push_section(&mut self, section: Section) -> Result {
        let header = &mut self.headers[self.file_header].1;
        let count = u16_at(header, NUMBER_OF_SECTIONS)
            .checked_add(1)
            .ok_or_else(|| {
                Error::other("struct.error", "'H' format requires 0 <= number <= 65535")
            })?;
        header[NUMBER_OF_SECTIONS..][..2].copy_from_slice(&count.to_le_bytes());
        self.order.push(self.all_sections.len());
        self.all_sections.push(section);
        Ok(())
    }

    /// Where the directory for signatures leads to
    pub fn security_directory(&self) -> Result<u32> {
        let i = self
            .directories
            .get(4)
            .ok_or_else(|| Error::other("IndexError", "list index out of range"))?;
        Ok(u32_at(&self.headers[*i].1, 0))
    }

    /// Whether somebody has signed it, with whatever key
    pub fn is_signed(&self) -> bool {
        self.directories.get(4).is_some_and(|i| {
            let directory = &self.headers[*i].1;
            u32_at(directory, 0) != 0 && u32_at(directory, 4) != 0
        })
    }

    pub fn file(&self, field: FileField) -> u64 {
        u32_at(&self.headers[self.file_header].1, field as usize).into()
    }

    pub fn clear_file(&mut self, field: FileField) {
        self.headers[self.file_header].1[field as usize..][..4].fill(0);
    }

    pub fn optional(&self, field: OptionalField) -> u64 {
        u32_at(&self.headers[self.optional_header].1, field as usize).into()
    }

    pub fn set_optional(&mut self, field: OptionalField, value: u64) -> Result {
        let value = to_u32(value)?.to_le_bytes();
        self.headers[self.optional_header].1[field as usize..][..4].copy_from_slice(&value);
        Ok(())
    }

    pub fn dll_characteristics(&self) -> u16 {
        u16_at(&self.headers[self.optional_header].1, DLL_CHARACTERISTICS)
    }

    pub fn set_dll_characteristics(&mut self, value: u16) {
        self.headers[self.optional_header].1[DLL_CHARACTERISTICS..][..2]
            .copy_from_slice(&value.to_le_bytes());
    }

    /// The file with all changes
    pub fn write(self) -> Result<Vec<u8>> {
        let mut data = self.data;
        let mut put = |offset: usize, header: &[u8]| {
            if let Some(there) = data.get_mut(offset..offset + header.len()) {
                there.copy_from_slice(header);
            } else {
                data.truncate(offset);
                data.extend(header);
            }
        };
        for (offset, header) in &self.headers {
            put(*offset, header);
        }
        for section in &self.all_sections {
            put(section.offset, &section.pack()?);
        }
        Ok(data)
    }
}

#[cfg(test)]
#[path = "../tests/pe.rs"]
pub(crate) mod tests;
