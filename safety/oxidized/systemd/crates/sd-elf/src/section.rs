//! Sections, some of which are compressed: gABI, "Section Compression", and `.zdebug_` sections of old files of GNU.

use std::cell::Cell;

use sd_compress::{Compression, decompress_blob, decompress_zlib_raw};

use crate::elf::{Elf, SHF_COMPRESSED};

/// A core file and the files of its program may be made to keep us busy. So there is only that much to give away.
pub struct Budget {
    /// Entries of tables that may still be looked at.
    entries: Cell<u64>,
    /// Bytes that may still be decompressed.
    bytes: Cell<u64>,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            entries: Cell::new(200_000_000),
            bytes: Cell::new(2 << 30),
        }
    }
}

impl Budget {
    pub fn take(&self, n: u64) -> bool {
        take(&self.entries, n)
    }
}

fn take(from: &Cell<u64>, n: u64) -> bool {
    let rest = from.get().checked_sub(n);
    from.set(rest.unwrap_or(0));
    rest.is_some()
}

/// What is in a section: a part of the file, which may be large, or what was compressed there.
#[derive(Debug)]
pub enum Data {
    InFile(std::ops::Range<usize>),
    Owned(Vec<u8>),
}

impl Default for Data {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl Data {
    /// For a part of the file.
    pub fn part_of(elf: &Elf<'_>, part: &[u8]) -> Self {
        let start = part.as_ptr().addr().wrapping_sub(elf.data.as_ptr().addr());
        Self::InFile(start..start.wrapping_add(part.len()))
    }

    /// With the same file as before.
    pub fn bytes<'a>(&'a self, elf: &Elf<'a>) -> &'a [u8] {
        match self {
            Self::InFile(range) => elf.data.get(range.clone()).unwrap_or_default(),
            Self::Owned(data) => data,
        }
    }
}

pub fn section_data(elf: &Elf<'_>, name: &str, budget: &Budget) -> Option<Data> {
    const ELFCOMPRESS_ZLIB: u64 = 1;
    const ELFCOMPRESS_ZSTD: u64 = 2;

    if let Some(section) = elf.section_by_name(name) {
        let bytes = elf.section_bytes(&section)?;
        if section.flags & SHF_COMPRESSED == 0 {
            return Some(Data::part_of(elf, bytes));
        }
        // `struct Elf64_Chdr` and `Elf32_Chdr`
        let word = elf.word_size();
        let kind = elf.number(bytes.get(..4)?);
        let size = elf.number(bytes.get(word..2 * word)?);
        let data = bytes.get(3 * word..)?;
        let compression = match kind {
            ELFCOMPRESS_ZLIB => return inflate(data, size, budget).map(Data::Owned),
            ELFCOMPRESS_ZSTD => Compression::Zstd,
            _ => return None,
        };
        let size = allowed(size, budget)?;
        return decompress_blob(compression, data, size)
            .ok()
            .map(Data::Owned);
    }
    let old = elf.section_by_name(&format!(".z{}", name.strip_prefix('.')?))?;
    let bytes = elf.section_bytes(&old)?.strip_prefix(b"ZLIB")?;
    let (size, data) = bytes.split_at_checked(8)?;
    let size = size.iter().fold(0, |n, b| n << 8 | u64::from(*b));
    inflate(data, size, budget).map(Data::Owned)
}

fn allowed(size: u64, budget: &Budget) -> Option<usize> {
    take(&budget.bytes, size).then(|| usize::try_from(size).ok())?
}

fn inflate(data: &[u8], size: u64, budget: &Budget) -> Option<Vec<u8>> {
    const WINDOW_BITS: i32 = 15;
    let mut out = vec![0; allowed(size, budget)?];
    decompress_zlib_raw(data, &mut out, WINDOW_BITS).ok()?;
    Some(out)
}

/// `.gnu_debugdata`: GDB, "MiniDebugInfo".
pub fn mini_debug_info(elf: &Elf<'_>, budget: &Budget) -> Option<Vec<u8>> {
    /// Nobody says how large it will be.
    const SIZE_MAX: u64 = 64 << 20;
    let section = elf.section_by_name(".gnu_debugdata")?;
    let size = allowed(SIZE_MAX, budget)?;
    decompress_blob(Compression::Xz, elf.section_bytes(&section)?, size).ok()
}
