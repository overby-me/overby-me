//! Makes ELF files and core files, as small as they can be.

use crate::elf::{EM_386, EM_X86_64, ET_CORE, PT_LOAD, PT_NOTE};

/// Writes numbers with the size and the order of a kind of file.
#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub is_64: bool,
    pub is_big_endian: bool,
}

pub const SMALL: Format = Format {
    is_64: false,
    is_big_endian: false,
};
pub const LARGE: Format = Format {
    is_64: true,
    is_big_endian: false,
};

impl Format {
    pub fn number(self, value: u64, size: usize) -> Vec<u8> {
        if self.is_big_endian {
            value.to_be_bytes()[8 - size..].to_vec()
        } else {
            value.to_le_bytes()[..size].to_vec()
        }
    }

    pub fn half(self, value: u64) -> Vec<u8> {
        self.number(value, 4)
    }

    pub fn word(self, value: u64) -> Vec<u8> {
        self.number(value, if self.is_64 { 8 } else { 4 })
    }

    pub fn words(self, values: &[u64]) -> Vec<u8> {
        values.iter().flat_map(|value| self.word(*value)).collect()
    }

    pub fn note(self, name: &str, kind: u32, desc: &[u8]) -> Vec<u8> {
        let mut name = name.as_bytes().to_vec();
        name.push(0);
        let mut note = self.half(name.len() as u64);
        note.extend(self.half(desc.len() as u64));
        note.extend(self.half(kind.into()));
        for part in [&name[..], desc] {
            note.extend(part);
            note.resize(note.len().next_multiple_of(4), 0);
        }
        note
    }
}

#[derive(Clone, Debug, Default)]
pub struct SectionSpec {
    pub name: &'static str,
    pub kind: u32,
    pub flags: u64,
    pub address: u64,
    pub data: Vec<u8>,
    /// Counted from 1.
    pub link: u32,
    pub entry_size: u64,
}

pub struct ElfSpec {
    pub format: Format,
    pub kind: u16,
    pub machine: u16,
    /// Kind, address, contents, and the size in memory if that is larger.
    pub segments: Vec<(u32, u64, Vec<u8>, u64)>,
    pub sections: Vec<SectionSpec>,
}

impl ElfSpec {
    pub fn new(format: Format, kind: u16) -> Self {
        Self {
            format,
            kind,
            machine: if format.is_64 { EM_X86_64 } else { EM_386 },
            segments: Vec::new(),
            sections: Vec::new(),
        }
    }

    pub fn header_size(&self) -> usize {
        if self.format.is_64 { 64 } else { 52 }
    }

    /// The headers of the segments are right behind that of the file, then come the segments and sections.
    pub fn build(&self) -> Vec<u8> {
        let f = self.format;
        let segment_size = if f.is_64 { 56 } else { 32 };
        let mut names = vec![0];
        let mut all: Vec<_> = vec![SectionSpec::default()];
        all.extend(self.sections.iter().cloned());
        all.push(SectionSpec {
            name: ".shstrtab",
            kind: 3,
            ..SectionSpec::default()
        });
        let name_offsets: Vec<_> = all
            .iter()
            .map(|section| {
                let offset = names.len();
                names.extend(section.name.as_bytes());
                names.push(0);
                offset as u64
            })
            .collect();
        all.last_mut().unwrap().data = names;

        let mut offset = self.header_size() + segment_size * self.segments.len();
        let mut place = |data: &[u8]| {
            let at = offset;
            offset += data.len();
            at as u64
        };
        // One without contents stands for the whole file.
        let segment_offsets: Vec<_> = self
            .segments
            .iter()
            .map(|s| if s.2.is_empty() { s.1 } else { place(&s.2) })
            .collect();
        let section_offsets: Vec<_> = all.iter().map(|s| place(&s.data)).collect();
        let headers = offset as u64;

        let mut out = b"\x7fELF".to_vec();
        out.extend([1 + u8::from(f.is_64), 1 + u8::from(f.is_big_endian), 1]);
        out.resize(16, 0);
        for (value, size) in [(u64::from(self.kind), 2), (self.machine.into(), 2), (1, 4)] {
            out.extend(f.number(value, size));
        }
        out.extend(f.words(&[0, self.header_size() as u64, headers]));
        out.extend(f.half(0));
        for value in [
            self.header_size(),
            segment_size,
            self.segments.len(),
            if f.is_64 { 64 } else { 40 },
            all.len(),
            all.len() - 1,
        ] {
            out.extend(f.number(value as u64, 2));
        }
        for ((kind, address, data, memory_size), offset) in
            self.segments.iter().zip(segment_offsets)
        {
            let size = data.len() as u64;
            out.extend(f.half((*kind).into()));
            if f.is_64 {
                out.extend(f.half(7));
            }
            out.extend(f.words(&[offset, *address, 0, size, size.max(*memory_size)]));
            if !f.is_64 {
                out.extend(f.half(7));
            }
            out.extend(f.word(1));
        }
        for data in self
            .segments
            .iter()
            .map(|s| &s.2)
            .chain(all.iter().map(|s| &s.data))
        {
            out.extend(data);
        }
        for ((section, name), offset) in all.iter().zip(name_offsets).zip(section_offsets) {
            out.extend(f.half(name));
            out.extend(f.half(section.kind.into()));
            out.extend(f.words(&[
                section.flags,
                section.address,
                offset,
                section.data.len() as u64,
            ]));
            out.extend(f.half(section.link.into()));
            out.extend(f.half(0));
            out.extend(f.words(&[1, section.entry_size]));
        }
        out
    }
}

/// An entry of a symbol table.
pub fn symbol(f: Format, name: u32, address: u64, size: u64, info: u8, section: u64) -> Vec<u8> {
    let info = f.number(info.into(), 2);
    let section = f.number(section, 2);
    let mut out = f.half(name.into());
    if f.is_64 {
        out.extend([info, section, f.words(&[address, size])].concat());
    } else {
        out.extend([f.words(&[address, size]), info, section].concat());
    }
    out
}

/// A core file: threads with their registers in the order of the kernel, more notes, and memory.
pub fn core(
    f: Format,
    machine: u16,
    threads: &[(u32, Vec<u64>)],
    notes: &[Vec<u8>],
    memory: &[(u64, Vec<u8>)],
) -> Vec<u8> {
    let (pid, registers) = if f.is_64 { (32, 112) } else { (24, 72) };
    let mut all = Vec::new();
    for (tid, values) in threads {
        let mut desc = vec![0; registers];
        desc[pid..pid + 4].copy_from_slice(&f.half((*tid).into()));
        desc.extend(f.words(values));
        all.extend(f.note("CORE", 1, &desc));
    }
    all.extend(notes.concat());
    let mut spec = ElfSpec::new(f, ET_CORE);
    spec.machine = machine;
    spec.segments.push((PT_NOTE, 0, all, 0));
    let segments = memory
        .iter()
        .map(|(address, data)| (PT_LOAD, *address, data.clone(), 0));
    spec.segments.extend(segments);
    spec.build()
}

/// `struct user_regs_struct`
pub fn x86_64(rip: u64, rsp: u64, rbp: u64) -> Vec<u64> {
    let mut registers = vec![0; 27];
    (registers[16], registers[19], registers[4]) = (rip, rsp, rbp);
    registers
}

/// `struct user_regs_struct32`
pub fn i386(eip: u64, esp: u64, ebp: u64) -> Vec<u64> {
    let mut registers = vec![0; 17];
    (registers[12], registers[15], registers[5]) = (eip, esp, ebp);
    registers
}

/// `struct user_pt_regs`
pub fn aarch64(pc: u64, sp: u64, fp: u64, lr: u64) -> Vec<u64> {
    let mut registers = vec![0; 34];
    (registers[32], registers[31], registers[29], registers[30]) = (pc, sp, fp, lr);
    registers
}
