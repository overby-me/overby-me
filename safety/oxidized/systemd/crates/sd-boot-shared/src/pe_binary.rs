//! `src/shared/pe-binary.c`: headers and sections of PE files, which EFI programs are.

use std::os::fd::BorrowedFd;

use nix::sys::stat::fstat;
use nix::sys::uio::pread;
use sd_basic::hexdecoct::hexmem;
use sd_basic::sha1::Sha1;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sha2::Digest;

use crate::uki::{UNIFIED_SECTIONS, unified_section_from_string};

const DOS_HEADER_SIZE: usize = 64;
/// The signature and `IMAGE_FILE_HEADER`, in front of the optional header.
const FILE_HEADER_SIZE: usize = 24;
const DATA_DIRECTORY_SIZE: u64 = 8;
const SECTION_HEADER_SIZE: usize = 40;

const MAGIC_PE32: u16 = 0x010b;
const MAGIC_PE32PLUS: u16 = 0x020b;
const IMAGE_SUBSYSTEM_EFI_APPLICATION: u16 = 10;

/// What our firmware runs.
#[cfg(target_arch = "x86_64")]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = Some(0x8664);
#[cfg(target_arch = "x86")]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = Some(0x014c);
#[cfg(target_arch = "aarch64")]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = Some(0xaa64);
#[cfg(target_arch = "arm")]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = Some(0x01c0);
#[cfg(target_arch = "riscv32")]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = Some(0x5032);
#[cfg(target_arch = "riscv64")]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = Some(0x5064);
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv32",
    target_arch = "riscv64"
)))]
const IMAGE_FILE_MACHINE_NATIVE: Option<u16> = None;

/// The caller makes sure that the field is there.
fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[derive(Clone, Debug)]
pub struct PeHeader {
    /// Where the header is in the file, `e_lfanew` of the DOS header.
    pub offset: u32,
    pub machine: u16,
    pub number_of_sections: u16,
    /// As it is in the file, checked to be complete.
    optional: Vec<u8>,
}

impl PeHeader {
    pub fn is_64bit(&self) -> bool {
        le16(&self.optional, 0) == MAGIC_PE32PLUS
    }

    pub fn subsystem(&self) -> u16 {
        le16(&self.optional, 68)
    }

    /// Where the field is in the file.
    fn optional_field(&self, offset: usize) -> u64 {
        u64::from(self.offset) + (FILE_HEADER_SIZE + offset) as u64
    }

    fn size_of_headers(&self) -> u32 {
        le32(&self.optional, 60)
    }

    /// `pe_header_get_data_directory()`: where the entry is in the optional header, and the size of what it is about.
    fn data_directory(&self, index: usize) -> Option<(usize, u32)> {
        let number_offset = if self.is_64bit() { 108 } else { 92 };
        if index >= le32(&self.optional, number_offset) as usize {
            return None;
        }
        let entry = number_offset + 4 + index * DATA_DIRECTORY_SIZE as usize;
        Some((entry, le32(&self.optional, entry + 4)))
    }

    /// Where the checksum is in the file.
    pub fn checksum_offset(&self) -> u64 {
        self.optional_field(CHECKSUM_OFFSET)
    }

    pub fn certificate_table(&self) -> Option<CertificateTable> {
        let (entry, size) = self.data_directory(IMAGE_DATA_DIRECTORY_INDEX_CERTIFICATION_TABLE)?;
        Some(CertificateTable {
            entry_offset: self.optional_field(entry),
            virtual_address: le32(&self.optional, entry),
            size,
        })
    }

    fn size(&self) -> u64 {
        (FILE_HEADER_SIZE + self.optional.len()) as u64
    }
}

/// The data directory for the signatures of Secure Boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertificateTable {
    /// Where the entry is in the file: an address and a size, of 32 bits each.
    pub entry_offset: u64,
    /// Where the table is in the file, 0 if there is none.
    pub virtual_address: u32,
    pub size: u32,
}

#[derive(Clone, Debug)]
pub struct SectionHeader {
    /// Padded with NUL.
    pub name: [u8; 8],
    pub virtual_size: u32,
    pub virtual_address: u32,
    pub size_of_raw_data: u32,
    pub pointer_to_raw_data: u32,
}

pub fn pe_section_table_find<'a>(
    sections: &'a [SectionHeader],
    name: &str,
) -> Option<&'a SectionHeader> {
    pe_section_table_position(sections, name).map(|i| &sections[i])
}

pub fn pe_section_table_position(sections: &[SectionHeader], name: &str) -> Option<usize> {
    let mut padded = [0; 8];
    padded
        .get_mut(..name.len())?
        .copy_from_slice(name.as_bytes());
    sections.iter().position(|s| s.name == padded)
}

/// Refuses an offset that is negative for the kernel in the same way as the kernel does.
fn pread_at(fd: BorrowedFd<'_>, buf: &mut [u8], offset: u64) -> Result<usize> {
    let Ok(offset) = i64::try_from(offset) else {
        return Err(Errno::EINVAL);
    };
    pread(fd, buf, offset)
}

fn read_exactly(fd: BorrowedFd<'_>, buf: &mut [u8], offset: u64, what: &str) -> Result {
    let n = pread_at(fd, buf, offset).map_err(|e| log_debug_errno!(e, "Failed to read {what}"))?;
    if n != buf.len() {
        log_debug!("Short read while reading {what}.");
        return Err(Errno::EBADMSG);
    }
    Ok(())
}

pub fn pe_load_headers(fd: BorrowedFd<'_>) -> Result<PeHeader> {
    let refuse = |why: &str| {
        log_debug!("{why}");
        Err(Errno::EBADMSG)
    };

    let mut dos = [0; DOS_HEADER_SIZE];
    read_exactly(fd, &mut dos, 0, "MZ executable header")?;
    if le16(&dos, 0) != 0x5a4d {
        return refuse("File lacks MZ executable header.");
    }

    let offset = le32(&dos, 60);
    let mut header = [0; FILE_HEADER_SIZE];
    read_exactly(fd, &mut header, offset.into(), "PE executable header")?;
    if &header[..4] != b"PE\0\0" {
        return refuse("File lacks PE executable header.");
    }
    let size_of_optional_header = le16(&header, 20);
    if size_of_optional_header < 2 {
        return refuse("Optional header size too short for magic.");
    }

    let mut optional = vec![0; size_of_optional_header.into()];
    let at = u64::from(offset) + FILE_HEADER_SIZE as u64;
    read_exactly(fd, &mut optional, at, "PE executable optional header")?;
    // Where the number of data directories is. They follow it, and end the header.
    let number_offset = match le16(&optional, 0) {
        MAGIC_PE32 => 92,
        MAGIC_PE32PLUS => 108,
        _ => return refuse("Optional header magic invalid."),
    };
    if optional.len() < number_offset + 4 {
        return refuse("Optional header too small.");
    }
    let number = le32(&optional, number_offset);
    if optional.len() as u64 != (number_offset + 4) as u64 + DATA_DIRECTORY_SIZE * u64::from(number)
    {
        return refuse("Optional header size mismatch.");
    }

    Ok(PeHeader {
        offset,
        machine: le16(&header, 4),
        number_of_sections: le16(&header, 6),
        optional,
    })
}

pub fn pe_load_sections(fd: BorrowedFd<'_>, pe_header: &PeHeader) -> Result<Vec<SectionHeader>> {
    let mut table = vec![0; SECTION_HEADER_SIZE * usize::from(pe_header.number_of_sections)];
    read_exactly(
        fd,
        &mut table,
        u64::from(pe_header.offset) + pe_header.size(),
        "section table",
    )?;

    // Whoever trusts the sizes would read or hash far more than there is.
    let st = fstat(fd).map_err(|e| log_debug_errno!(e, "Failed to stat PE file"))?;
    let sections: Vec<_> = table
        .as_chunks::<SECTION_HEADER_SIZE>()
        .0
        .iter()
        .map(|b| {
            let mut name = [0; 8];
            name.copy_from_slice(&b[..8]);
            SectionHeader {
                name,
                virtual_size: le32(b, 8),
                virtual_address: le32(b, 12),
                size_of_raw_data: le32(b, 16),
                pointer_to_raw_data: le32(b, 20),
            }
        })
        .collect();
    if sections.iter().any(|s| {
        s.size_of_raw_data != 0
            && u64::from(s.pointer_to_raw_data) + u64::from(s.size_of_raw_data) > st.st_size as u64
    }) {
        log_debug!("PE section raw data exceeds file size.");
        return Err(Errno::EBADMSG);
    }
    Ok(sections)
}

pub fn pe_load_headers_and_sections(fd: BorrowedFd<'_>) -> Result<(PeHeader, Vec<SectionHeader>)> {
    let pe_header = pe_load_headers(fd)?;
    let sections = pe_load_sections(fd, &pe_header)?;
    Ok((pe_header, sections))
}

/// `EBADMSG` if it is larger than `max_size`.
pub fn pe_read_section_data(
    fd: BorrowedFd<'_>,
    section: &SectionHeader,
    max_size: usize,
) -> Result<Vec<u8>> {
    let n = section.virtual_size.min(section.size_of_raw_data) as usize;
    if n > max_size {
        return Err(Errno::EBADMSG);
    }
    let mut data = vec![0; n];
    match pread(fd, &mut data, section.pointer_to_raw_data.into())? {
        m if m == n => Ok(data),
        _ => Err(Errno::EBADMSG),
    }
}

/// A section with text, which may be padded with NUL but must not contain any. What is not UTF-8 is replaced.
pub fn pe_read_section_text(
    fd: BorrowedFd<'_>,
    section: &SectionHeader,
    max_size: usize,
) -> Result<String> {
    let mut data = pe_read_section_data(fd, section, max_size)?;
    if let Some(nul) = data.iter().position(|b| *b == 0) {
        if data[nul..].iter().any(|b| *b != 0) {
            return Err(Errno::EBADMSG);
        }
        data.truncate(nul);
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// `ENXIO` if there is no such section.
pub fn pe_read_section_text_by_name(
    fd: BorrowedFd<'_>,
    sections: &[SectionHeader],
    name: &str,
    max_size: usize,
) -> Result<String> {
    pe_read_section_text(
        fd,
        pe_section_table_find(sections, name).ok_or(Errno::ENXIO)?,
        max_size,
    )
}

pub fn pe_is_uki(pe_header: &PeHeader, sections: &[SectionHeader]) -> bool {
    pe_header.subsystem() == IMAGE_SUBSYSTEM_EFI_APPLICATION
        && [".osrel", ".linux"]
            .iter()
            .all(|n| pe_section_table_find(sections, n).is_some())
}

/// Carries more resources for a UKI.
pub fn pe_is_addon(pe_header: &PeHeader, sections: &[SectionHeader]) -> bool {
    let has = |n: &str| pe_section_table_find(sections, n).is_some();
    pe_header.subsystem() == IMAGE_SUBSYSTEM_EFI_APPLICATION
        && !has(".linux")
        && [".cmdline", ".dtb", ".initrd", ".ucode"]
            .iter()
            .any(|n| has(n))
}

pub fn pe_is_native(pe_header: &PeHeader) -> bool {
    IMAGE_FILE_MACHINE_NATIVE == Some(pe_header.machine)
}

pub fn pe_is_native_fd(fd: BorrowedFd<'_>) -> Result<bool> {
    pe_load_headers(fd).map(|h| pe_is_native(&h))
}

#[cfg(test)]
#[path = "tests/pe_binary.rs"]
pub(crate) mod tests;

const CHECKSUM_OFFSET: usize = 64;
const IMAGE_DATA_DIRECTORY_INDEX_CERTIFICATION_TABLE: usize = 4;

/// A section may be larger in memory than in the file, but hashing gigabytes of zeroes for a tiny file has no use.
const UKI_HASH_VIRTUAL_SIZE_PADDING_MAX: u64 = 64 * 1024 * 1024;

enum Hasher {
    Sha1(Sha1),
    Sha256(sha2::Sha256),
    Sha384(sha2::Sha384),
    Sha512(sha2::Sha512),
}

impl Hasher {
    fn new(alg: &str) -> Result<Self> {
        match alg.to_ascii_uppercase().as_str() {
            "SHA1" => Ok(Self::Sha1(Sha1::new())),
            "SHA256" => Ok(Self::Sha256(sha2::Sha256::new())),
            "SHA384" => Ok(Self::Sha384(sha2::Sha384::new())),
            "SHA512" => Ok(Self::Sha512(sha2::Sha512::new())),
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(d) => d.process_bytes(data),
            Self::Sha256(d) => d.update(data),
            Self::Sha384(d) => d.update(data),
            Self::Sha512(d) => d.update(data),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Self::Sha1(d) => d.finish().to_vec(),
            Self::Sha256(d) => d.finalize().to_vec(),
            Self::Sha384(d) => d.finalize().to_vec(),
            Self::Sha512(d) => d.finalize().to_vec(),
        }
    }
}

fn hash_file(fd: BorrowedFd<'_>, hasher: &mut Hasher, mut offset: u64, mut size: u64) -> Result {
    log_debug!("Hashing {size} @ {offset} → {}", offset + size);
    let mut buffer = vec![0; 64 * 1024];
    while size > 0 {
        let m = size.min(buffer.len() as u64) as usize;
        let n = pread_at(fd, &mut buffer[..m], offset)
            .map_err(|e| log_debug_errno!(e, "Failed to read file for hashing"))?;
        if n != m {
            log_debug!("Short read while hashing.");
            return Err(Errno::EBADMSG);
        }
        hasher.update(&buffer[..m]);
        offset += m as u64;
        size -= m as u64;
    }
    Ok(())
}

/// The Authenticode hash of a PE file, which Secure Boot signatures and the measurements of the firmware are about:
/// everything but the checksum and the signatures. The algorithm is a name such as "SHA256".
pub fn pe_hash(fd: BorrowedFd<'_>, alg: &str) -> Result<Vec<u8>> {
    let refuse = |why: &str| {
        log_debug!("{why}");
        Err(Errno::EBADMSG)
    };
    let st = fstat(fd).map_err(|e| log_debug_errno!(e, "Failed to stat file"))?;
    sd_basic::stat_util::stat_verify_regular(&st)
        .map_err(|e| log_debug_errno!(e, "Not a regular file"))?;
    let file_size = st.st_size as u64;

    let (header, mut sections) = pe_load_headers_and_sections(fd)?;
    let Some((entry, certificates_size)) =
        header.data_directory(IMAGE_DATA_DIRECTORY_INDEX_CERTIFICATION_TABLE)
    else {
        return refuse("File lacks certificate table.");
    };
    let mut hasher = Hasher::new(alg)?;

    let checksum = header.optional_field(CHECKSUM_OFFSET);
    hash_file(fd, &mut hasher, 0, checksum)?;
    let after_checksum = checksum + 4;
    let directory = header.optional_field(entry);
    hash_file(fd, &mut hasher, after_checksum, directory - after_checksum)?;
    let after_directory = directory + DATA_DIRECTORY_SIZE;
    let mut p = u64::from(header.size_of_headers());
    if p < after_directory {
        return refuse("SizeOfHeaders too short.");
    }
    hash_file(fd, &mut hasher, after_directory, p - after_directory)?;

    sections.sort_by_key(|s| s.pointer_to_raw_data);
    for s in &sections {
        hash_file(
            fd,
            &mut hasher,
            s.pointer_to_raw_data.into(),
            s.size_of_raw_data.into(),
        )?;
        p += u64::from(s.size_of_raw_data);
    }

    if file_size > p {
        let Some(rest) = (file_size - p).checked_sub(certificates_size.into()) else {
            return refuse("No space for certificate table, refusing.");
        };
        hash_file(fd, &mut hasher, p, rest)?;
        if file_size % 8 != 0 {
            hasher.update(&[0; 8][..8 - (file_size % 8) as usize]);
        }
    }
    Ok(hasher.finish())
}

/// What belongs into the checksum field of the header.
pub fn pe_checksum(fd: BorrowedFd<'_>) -> Result<u32> {
    let header = pe_load_headers(fd)?;
    let checksum_offset = header.optional_field(CHECKSUM_OFFSET);
    let field = checksum_offset..checksum_offset + 4;

    let mut checksum = 0u32;
    let mut off = 0u64;
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = pread(fd, &mut buf, off as i64)
            .map_err(|e| log_debug_errno!(e, "Failed to read from PE file"))?;
        if n == 0 {
            break;
        }
        if n % 2 != 0 {
            log_debug!("Short read from PE file");
            return Err(Errno::EIO);
        }
        for i in (0..n).step_by(2) {
            if !field.contains(&(off + i as u64)) {
                checksum += u32::from(le16(&buf, i));
                checksum = (checksum >> 16) + (checksum & 0xffff);
            }
        }
        off += n as u64;
    }
    checksum = (checksum >> 16) + (checksum & 0xffff);
    Ok(checksum.wrapping_add(off as u32))
}

/// The hashes of the sections of a UKI, as they are in memory, which is what the stub measures. The indexes are those
/// of [`UNIFIED_SECTIONS`].
pub fn uki_hash(
    fd: BorrowedFd<'_>,
    alg: &str,
) -> Result<[Option<Vec<u8>>; UNIFIED_SECTIONS.len()]> {
    let mut hashes: [Option<Vec<u8>>; UNIFIED_SECTIONS.len()] = Default::default();
    let (_, sections) = pe_load_headers_and_sections(fd)?;
    for s in &sections {
        let end = s.name.iter().position(|b| *b == 0).unwrap_or(s.name.len());
        let Some(i) = std::str::from_utf8(&s.name[..end])
            .ok()
            .and_then(unified_section_from_string)
        else {
            continue;
        };
        if hashes[i].is_some() {
            log_debug!("Duplicate section");
            return Err(Errno::EBADMSG);
        }
        let mut hasher = Hasher::new(alg)?;
        let size = s.virtual_size.min(s.size_of_raw_data);
        hash_file(fd, &mut hasher, s.pointer_to_raw_data.into(), size.into())?;
        let mut remaining = u64::from(s.virtual_size.saturating_sub(s.size_of_raw_data));
        if remaining > UKI_HASH_VIRTUAL_SIZE_PADDING_MAX {
            log_debug!(
                "Section VirtualSize exceeds SizeOfRawData by {remaining} bytes (cap {UKI_HASH_VIRTUAL_SIZE_PADDING_MAX}); refusing to hash."
            );
            return Err(Errno::EBADMSG);
        }
        while remaining > 0 {
            let n = remaining.min(1024);
            hasher.update(&[0; 1024][..n as usize]);
            remaining -= n;
        }
        let hash = hasher.finish();
        log_debug!(
            "Section {} with {alg} is {}.",
            UNIFIED_SECTIONS[i],
            hexmem(&hash)
        );
        hashes[i] = Some(hash);
    }
    Ok(hashes)
}
