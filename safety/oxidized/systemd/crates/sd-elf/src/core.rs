//! Core files as Linux writes them: `fs/binfmt_elf.c`, and core(5). Segments are the memory, notes the threads and more.

use crate::elf::{EM_386, EM_AARCH64, EM_X86_64, Elf, Note, PT_LOAD, Segment};
use crate::frame::Registers;

/// getauxval(3)
const AT_PHDR: u64 = 3;

const NT_PRSTATUS: u32 = 1;
const NT_AUXV: u32 = 6;
const NT_FILE: u32 = 0x4649_4c45;
/// `struct user_pac_mask`: which bits of an address have its signature.
const NT_ARM_PAC_MASK: u32 = 0x406;

pub struct Core<'a> {
    pub elf: Elf<'a>,
    /// Sorted.
    segments: Vec<Segment>,
    /// `AT_PHDR`: where the program's own are in memory.
    pub program_headers: Option<u64>,
}

pub struct Thread {
    pub tid: u32,
    pub registers: Registers,
}

/// An entry of `NT_FILE`.
pub struct MappedFile<'a> {
    pub start: u64,
    pub end: u64,
    pub path: &'a [u8],
}

impl<'a> Core<'a> {
    pub fn new(elf: Elf<'a>) -> Self {
        let mut segments: Vec<_> = elf.segments().filter(|s| s.kind == PT_LOAD).collect();
        segments.sort_by_key(|s| s.address);
        let mut core = Self {
            elf,
            segments,
            program_headers: None,
        };
        core.program_headers = core.auxiliary(AT_PHDR);
        core
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// The memory from an address on, as far as it is in the file without a gap.
    pub fn memory(&self, address: u64) -> Option<&'a [u8]> {
        let i = self.segments.partition_point(|s| s.address <= address);
        let first = &self.segments[i.checked_sub(1)?];
        let skipped = address - first.address;
        if skipped >= first.file_size {
            return None;
        }
        let start = first.offset.checked_add(skipped)?;
        let mut size = first.file_size - skipped;
        // Neighbours in memory are often neighbours in the file.
        let mut last = first;
        for next in &self.segments[i..] {
            let is_next = last.file_size == last.memory_size
                && last.address.checked_add(last.memory_size) == Some(next.address)
                && last.offset.checked_add(last.file_size) == Some(next.offset);
            if !is_next || next.file_size == 0 {
                break;
            }
            size = size.checked_add(next.file_size)?;
            last = next;
        }
        // The file may be shorter than it should be.
        let size = size.min((self.elf.data.len() as u64).checked_sub(start)?);
        self.elf.bytes(start, size)
    }

    pub fn word(&self, address: u64) -> Option<u64> {
        let word = self.memory(address)?.get(..self.elf.word_size())?;
        Some(self.elf.number(word))
    }

    fn note(&self, kind: u32) -> Option<Note<'a>> {
        self.elf.notes().find(|note| note.kind == kind)
    }

    /// getauxval(3)
    fn auxiliary(&self, kind: u64) -> Option<u64> {
        let size = self.elf.word_size();
        self.note(NT_AUXV)?
            .desc
            .chunks_exact(2 * size)
            .map(|entry| {
                (
                    self.elf.number(&entry[..size]),
                    self.elf.number(&entry[size..]),
                )
            })
            .find(|(key, _)| *key == kind)
            .map(|(_, value)| value)
    }

    pub fn mapped_files(&self) -> Vec<MappedFile<'a>> {
        self.read_mapped_files().unwrap_or_default()
    }

    fn read_mapped_files(&self) -> Option<Vec<MappedFile<'a>>> {
        let size = self.elf.word_size();
        let desc = self.note(NT_FILE)?.desc;
        let count = self.elf.number(desc.get(..size)?);
        let entries_size = usize::try_from(count).ok()?.checked_mul(3 * size)?;
        let (entries, names) = desc.get(2 * size..)?.split_at_checked(entries_size)?;
        Some(
            entries
                .chunks_exact(3 * size)
                .zip(names.split(|b| *b == 0))
                .map(|(entry, path)| MappedFile {
                    start: self.elf.number(&entry[..size]),
                    end: self.elf.number(&entry[size..2 * size]),
                    path,
                })
                .collect(),
        )
    }

    /// Whether we know how to go up a stack of this architecture.
    pub fn is_supported(&self) -> bool {
        matches!(
            (self.elf.machine, self.elf.is_64),
            (EM_X86_64 | EM_AARCH64, true) | (EM_386, false)
        )
    }

    pub fn threads(&self) -> impl Iterator<Item = Thread> {
        // `struct elf_prstatus`, `include/linux/elfcore.h`, and `struct compat_elf_prstatus`.
        let (pid, registers) = if self.elf.is_64 { (32, 112) } else { (24, 72) };
        let word = self.elf.word_size();
        self.elf
            .notes()
            .filter(|note| note.kind == NT_PRSTATUS)
            .filter_map(move |note| {
                let words: Vec<_> = note
                    .desc
                    .get(registers..)?
                    .chunks_exact(word)
                    .map(|word| self.elf.number(word))
                    .collect();
                Some(Thread {
                    tid: self.elf.number(note.desc.get(pid..pid + 4)?) as u32,
                    registers: self.registers(&words)?,
                })
            })
    }

    /// The registers with the numbers that DWARF has for them, and the program counter at the end.
    fn registers(&self, words: &[u64]) -> Option<Registers> {
        // `struct user_regs_struct`, in the order of psABI, x86-64, figure 3.36: rax, rdx, rcx, rbx, rsi, rdi, rbp, rsp,
        // r8 to r15, and the return address.
        const X86_64: &[usize] = &[10, 12, 11, 5, 13, 14, 4, 19, 9, 8, 7, 6, 3, 2, 1, 0, 16];
        // `struct user_regs_struct32`, in the order of psABI, Intel386, table 2.14: eax, ecx, edx, ebx, esp, ebp, esi, edi,
        // and the return address.
        const I386: &[usize] = &[6, 1, 2, 0, 15, 5, 3, 4, 12];
        let order = match self.elf.machine {
            EM_X86_64 => X86_64,
            EM_386 => I386,
            // `struct user_pt_regs`: x0 to x30, sp and pc, which are 0 to 32 for DWARF as well.
            _ => return Some(Registers::new(words.get(..33)?)),
        };
        let words: Option<Vec<_>> = order.iter().map(|i| words.get(*i).copied()).collect();
        Some(Registers::new(&words?))
    }

    /// The bits of a return address on AArch64 that are its signature.
    pub fn signature_mask(&self) -> u64 {
        // The one for data comes first.
        self.note(NT_ARM_PAC_MASK)
            .filter(|_| self.elf.machine == EM_AARCH64)
            .and_then(|note| note.desc.get(8..16))
            .map_or(0, |mask| self.elf.number(mask))
    }
}
