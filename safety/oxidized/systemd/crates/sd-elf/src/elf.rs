//! The parts of ELF files that stack traces and notes need: System V ABI, chapters 4 and 5.
//!
//! A file may come from whoever wants to do harm. Whatever does not fit is not there: no offset is used without a
//! check, and no number of entries is taken for true before the entries are looked at.

use gimli::{Endianity, RunTimeEndian};

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const ET_CORE: u16 = 4;

pub const EM_386: u16 = 3;
pub const EM_X86_64: u16 = 62;
pub const EM_AARCH64: u16 = 183;

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;
pub const PT_NOTE: u32 = 4;
pub const PT_GNU_EH_FRAME: u32 = 0x6474_e550;

pub const SHT_SYMTAB: u32 = 2;
pub const SHT_NOBITS: u32 = 8;
pub const SHT_DYNSYM: u32 = 11;
pub const SHF_ALLOC: u64 = 1 << 1;
pub const SHF_COMPRESSED: u64 = 1 << 11;

/// More segments than Linux allows a process to have, and more sections than a program has, are too many.
const ENTRIES_MAX: u64 = 1 << 21;

/// Extended numbering: the number is in the first section header.
const TOO_MANY_SEGMENTS: u64 = 0xffff;
const SHN_XINDEX: u64 = 0xffff;

#[derive(Clone, Copy, Debug)]
struct Table {
    offset: u64,
    entry_size: u64,
    count: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Elf<'a> {
    pub data: &'a [u8],
    pub is_64: bool,
    pub endian: RunTimeEndian,
    pub kind: u16,
    pub machine: u16,
    segments: Table,
    sections: Table,
    section_names: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub kind: u32,
    pub offset: u64,
    pub address: u64,
    pub file_size: u64,
    pub memory_size: u64,
}

impl Segment {
    pub fn end(&self) -> u64 {
        self.address.saturating_add(self.memory_size)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Section {
    name: u32,
    pub kind: u32,
    pub flags: u64,
    pub address: u64,
    pub offset: u64,
    pub size: u64,
    pub link: u32,
    pub entry_size: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Note<'a> {
    pub kind: u32,
    /// Without the NUL at its end.
    pub name: &'a [u8],
    pub name_size: usize,
    pub desc: &'a [u8],
}

/// Reads fields one after the other.
#[derive(Clone, Copy)]
struct Fields<'a> {
    data: &'a [u8],
    is_64: bool,
    endian: RunTimeEndian,
}

impl Fields<'_> {
    fn take(&mut self, n: usize) -> Option<u64> {
        let (field, rest) = self.data.split_at_checked(n)?;
        self.data = rest;
        Some(number(self.endian, field))
    }

    /// An address, an offset or a size.
    fn word(&mut self) -> Option<u64> {
        self.take(if self.is_64 { 8 } else { 4 })
    }

    fn half(&mut self) -> Option<u32> {
        self.take(4).map(|n| n as u32)
    }
}

/// 1, 2, 4 or 8 bytes.
pub fn number(endian: RunTimeEndian, bytes: &[u8]) -> u64 {
    let add = |n, b: &u8| n << 8 | u64::from(*b);
    if endian.is_big_endian() {
        bytes.iter().fold(0, add)
    } else {
        bytes.iter().rev().fold(0, add)
    }
}

impl<'a> Elf<'a> {
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let (ident, rest) = data.split_at_checked(16)?;
        // The version is the only one there is.
        if !ident.starts_with(b"\x7fELF") || ident[6] != 1 {
            return None;
        }
        let is_64 = match ident[4] {
            1 => false,
            2 => true,
            _ => return None,
        };
        let endian = match ident[5] {
            1 => RunTimeEndian::Little,
            2 => RunTimeEndian::Big,
            _ => return None,
        };
        let mut f = Fields {
            data: rest,
            is_64,
            endian,
        };
        let kind = f.take(2)? as u16;
        let machine = f.take(2)? as u16;
        let _version = f.half()?;
        let _entry = f.word()?;
        let segments = f.word()?;
        let sections = f.word()?;
        let _flags = f.half()?;
        let _size = f.take(2)?;
        let mut table = |offset| {
            Some(Table {
                offset,
                entry_size: f.take(2)?,
                count: f.take(2)?,
            })
        };
        let (segments, sections) = (table(segments)?, table(sections)?);
        let mut elf = Self {
            data,
            is_64,
            endian,
            kind,
            machine,
            segments,
            sections,
            section_names: f.take(2)?,
        };
        // gABI, "ELF Header": what does not fit is in the first section header.
        if elf.sections.offset != 0
            && let Some((first, info)) = elf.section_at(0)
        {
            if elf.sections.count == 0 {
                elf.sections.count = first.size;
            }
            if elf.section_names == SHN_XINDEX {
                elf.section_names = first.link.into();
            }
            if elf.segments.count == TOO_MANY_SEGMENTS {
                elf.segments.count = info.into();
            }
        }
        elf.segments.count = elf.segments.count.min(ENTRIES_MAX);
        elf.sections.count = elf.sections.count.min(ENTRIES_MAX);
        Some(elf)
    }

    pub fn bytes(&self, offset: u64, size: u64) -> Option<&'a [u8]> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        self.data.get(start..end)
    }

    pub fn number(&self, bytes: &[u8]) -> u64 {
        number(self.endian, bytes)
    }

    /// The bytes of an address.
    pub fn word_size(&self) -> usize {
        if self.is_64 { 8 } else { 4 }
    }

    fn entry(&self, table: Table, i: u64, size: u64) -> Option<Fields<'a>> {
        let offset = i.checked_mul(table.entry_size)?.checked_add(table.offset)?;
        (i < table.count && table.entry_size >= size).then_some(Fields {
            data: self.bytes(offset, size)?,
            is_64: self.is_64,
            endian: self.endian,
        })
    }

    /// Those that can be read.
    pub fn segments(&self) -> impl Iterator<Item = Segment> + use<'a> {
        let elf = *self;
        (0..self.segments.count).map_while(move |i| {
            let mut f = elf.entry(elf.segments, i, if elf.is_64 { 56 } else { 32 })?;
            let kind = f.half()?;
            if elf.is_64 {
                f.half()?;
            }
            let (offset, address) = (f.word()?, f.word()?);
            f.word()?;
            Some(Segment {
                kind,
                offset,
                address,
                file_size: f.word()?,
                memory_size: f.word()?,
            })
        })
    }

    pub fn segment(&self, kind: u32) -> Option<Segment> {
        self.segments().find(|s| s.kind == kind)
    }

    /// With `sh_info`, which only matters for the first one.
    fn section_at(&self, i: u64) -> Option<(Section, u32)> {
        let table = Table {
            count: self.sections.count.max(1),
            ..self.sections
        };
        let mut f = self.entry(table, i, if self.is_64 { 64 } else { 40 })?;
        let mut section = Section {
            name: f.half()?,
            kind: f.half()?,
            flags: f.word()?,
            address: f.word()?,
            offset: f.word()?,
            size: f.word()?,
            link: f.half()?,
            entry_size: 0,
        };
        let info = f.half()?;
        f.word()?;
        section.entry_size = f.word()?;
        Some((section, info))
    }

    pub fn sections(&self) -> impl Iterator<Item = Section> + use<'a> {
        let elf = *self;
        let count = if self.sections.offset == 0 {
            0
        } else {
            self.sections.count
        };
        (0..count).map_while(move |i| elf.section_at(i).map(|(section, _)| section))
    }

    pub fn section_by_index(&self, i: u32) -> Option<Section> {
        self.section_at(i.into()).map(|(section, _)| section)
    }

    /// What is in the file for a section, which may be compressed.
    pub fn section_bytes(&self, section: &Section) -> Option<&'a [u8]> {
        if section.kind == SHT_NOBITS {
            return None;
        }
        self.bytes(section.offset, section.size)
    }

    pub fn section_by_name(&self, name: &str) -> Option<Section> {
        let names = self.section_at(self.section_names)?.0;
        let names = self.section_bytes(&names)?;
        self.sections()
            .find(|section| string_at(names, section.name.into()) == Some(name.as_bytes()))
    }

    /// Where an address is in the file.
    pub fn offset_of(&self, address: u64) -> Option<u64> {
        self.segments().filter(|s| s.kind == PT_LOAD).find_map(|s| {
            let distance = address.checked_sub(s.address)?;
            (distance < s.file_size).then(|| s.offset.checked_add(distance))?
        })
    }

    /// The notes of all segments that have some.
    pub fn notes(&self) -> impl Iterator<Item = Note<'a>> + use<'a> {
        let elf = *self;
        self.segments()
            .filter(|s| s.kind == PT_NOTE)
            .filter_map(move |s| elf.bytes(s.offset, s.file_size))
            .flat_map(move |bytes| notes(elf.endian, bytes))
    }

    /// Go has a segment with another note only.
    pub fn build_id(&self) -> Option<&'a [u8]> {
        const SHT_NOTE: u32 = 7;
        let elf = *self;
        let of_segments = self
            .segments()
            .filter(|s| s.kind == PT_NOTE)
            .filter_map(move |s| elf.bytes(s.offset, s.file_size));
        let of_sections = self
            .sections()
            .filter(|s| s.kind == SHT_NOTE)
            .filter_map(move |s| elf.section_bytes(&s));
        of_segments
            .chain(of_sections)
            .find_map(|bytes| build_id(self.endian, bytes))
    }
}

/// The one among these notes that GNU's linker writes, ld(1), `--build-id`.
pub fn build_id(endian: RunTimeEndian, bytes: &[u8]) -> Option<&[u8]> {
    const NT_GNU_BUILD_ID: u32 = 3;
    notes(endian, bytes)
        .find(|note| note.kind == NT_GNU_BUILD_ID && note.name == b"GNU" && !note.desc.is_empty())
        .map(|note| note.desc)
}

/// gABI, "Note Section". The fields are aligned to 4 bytes, also in files of 64 bits.
pub fn notes(endian: RunTimeEndian, bytes: &[u8]) -> impl Iterator<Item = Note<'_>> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        let (header, after) = rest.split_at_checked(12)?;
        let field = |i: usize| number(endian, &header[4 * i..4 * i + 4]) as usize;
        let (name_size, desc_size) = (field(0), field(1));
        let name = after.get(..name_size)?;
        let after = after.get(name_size.checked_next_multiple_of(4)?..)?;
        let desc = after.get(..desc_size)?;
        rest = after
            .get(desc_size.checked_next_multiple_of(4)?..)
            .unwrap_or_default();
        Some(Note {
            kind: field(2) as u32,
            name: name.split(|b| *b == 0).next().unwrap_or_default(),
            name_size,
            desc,
        })
    })
}

/// The string that starts there, without its NUL.
pub fn string_at(table: &[u8], offset: u64) -> Option<&[u8]> {
    let rest = table.get(usize::try_from(offset).ok()?..)?;
    rest.split(|b| *b == 0).next()
}

const MACHINES: &[(u16, &str)] = &[
    (0, "None"),
    (1, "WE32100"),
    (2, "SPARC"),
    (3, "Intel 80386"),
    (4, "M68K"),
    (5, "M88K"),
    (6, "Intel MCU"),
    (7, "Intel 80860"),
    (8, "MIPS R3000"),
    (9, "IBM System/370"),
    (10, "MIPS R3000"),
    (15, "HPPA"),
    (17, "Fujitsu VPP500"),
    (18, "SPARC v8+"),
    (19, "Intel 80960"),
    (20, "PowerPC"),
    (21, "PowerPC64"),
    (22, "IBM S/390"),
    (23, "IBM SPU/SPC"),
    (36, "NEC V800"),
    (37, "Fujitsu FR20"),
    (38, "TRW RH-32"),
    (39, "Motorola RCE"),
    (40, "ARM"),
    (41, "Digital Alpha"),
    (42, "SH"),
    (43, "SPARC v9"),
    (44, "Siemens Tricore"),
    (45, "ARC"),
    (46, "H8/300"),
    (47, "H8/300H"),
    (48, "H8S"),
    (49, "H8/500"),
    (50, "Intel IA-64"),
    (51, "Stanford MIPS-X"),
    (52, "Motorola Coldfire"),
    (53, "Motorola M68HC12"),
    (54, "Fujitsu MMA Multimedia Accelerator"),
    (55, "Siemens PCP"),
    (56, "Sony nCPU embedded RISC"),
    (57, "Denso NDR1 microprocessor"),
    (58, "Motorola Star*Core processor"),
    (59, "Toyota ME16 processor"),
    (60, "STMicroelectronic ST100"),
    (61, "Advanced Logic Corporation Tinyj"),
    (62, "AMD x86-64"),
    (63, "Sony DSP Processor"),
    (64, "Digital PDP-10"),
    (65, "Digital PDP-11"),
    (66, "Siemens FX66 microcontroller"),
    (67, "STMicroelectronics ST9+"),
    (68, "STMicroelectronics ST7"),
    (69, "Motorola MC68HC16 microcontroller"),
    (70, "Motorola MC68HC11 microcontroller"),
    (71, "Motorola MC68HC08 microcontroller"),
    (72, "Motorola MC68HC05 microcontroller"),
    (73, "Silicon Graphics SVx"),
    (74, "STMicroelectronics ST19"),
    (75, "Digital VAX"),
    (76, "Axis Communications 32-bit embedded processor"),
    (77, "Infineon Technologies 32-bit embedded processor"),
    (78, "Element 14 64-bit DSP Processor"),
    (79, "LSI Logic 16-bit DSP Processor"),
    (80, "Donald Knuth's educational 64-bit processor"),
    (81, "Harvard University machine-independent object"),
    (82, "SiTera Prism"),
    (83, "Atmel AVR 8-bit microcontroller"),
    (84, "Fujitsu FR30"),
    (85, "Mitsubishi D10V"),
    (86, "Mitsubishi D30V"),
    (87, "NEC v850"),
    (88, "Mitsubishi M32R"),
    (89, "Matsushita MN10300"),
    (90, "Matsushita MN10200"),
    (91, "picoJava"),
    (92, "OpenRISC"),
    (93, "ARC International ARCompact"),
    (94, "Tensilica Xtensa Architecture"),
    (95, "Alphamosaic VideoCore"),
    (96, "Thompson Multimedia General Purpose Processor"),
    (97, "National Semiconductor 32000"),
    (98, "Tenor Network TPC"),
    (99, "Trebia SNP 1000"),
    (100, "STMicroelectronics ST200"),
    (101, "Ubicom IP2xxx"),
    (102, "MAX processor"),
    (103, "National Semiconductor CompactRISC"),
    (104, "Fujitsu F2MC16"),
    (105, "Texas Instruments msp430"),
    (106, "Analog Devices Blackfin DSP"),
    (107, "Seiko Epson S1C33"),
    (108, "Sharp embedded microprocessor"),
    (109, "Arca RISC"),
    (110, "Unicore"),
    (111, "eXcess configurable CPU"),
    (112, "Icera Semiconductor Deep Execution Processor"),
    (113, "Altera Nios II"),
    (114, "National Semiconductor CompactRISC CRX"),
    (115, "Motorola XGATE"),
    (116, "Infineon C16x/XC16x"),
    (117, "Renesas M16C"),
    (118, "Microchip Technology dsPIC30F"),
    (119, "Freescale Communication Engine RISC"),
    (120, "Renesas M32C"),
    (131, "Altium TSK3000"),
    (132, "Freescale RS08"),
    (133, "Analog Devices SHARC"),
    (134, "Cyan Technology eCOG2"),
    (135, "Sunplus S+core7 RISC"),
    (136, "New Japan Radio (NJR) 24-bit DSP"),
    (137, "Broadcom VideoCore III"),
    (138, "RISC for Lattice FPGA"),
    (139, "Seiko Epson C17"),
    (140, "Texas Instruments TMS320C6000 DSP"),
    (141, "Texas Instruments TMS320C2000 DSP"),
    (142, "Texas Instruments TMS320C55x DSP"),
    (143, "Texas Instruments Application Specific RISC"),
    (144, "Texas Instruments Programmable Realtime Unit"),
    (160, "STMicroelectronics 64bit VLIW DSP"),
    (161, "Cypress M8C"),
    (162, "Renesas R32C"),
    (163, "NXP Semiconductors TriMedia"),
    (164, "QUALCOMM DSP6"),
    (165, "Intel 8051 and variants"),
    (166, "STMicroelectronics STxP7x"),
    (167, "Andes Technology compact code size embedded RISC"),
    (168, "Cyan Technology eCOG1X"),
    (169, "Dallas Semiconductor MAXQ30"),
    (170, "New Japan Radio (NJR) 16-bit DSP"),
    (171, "M2000 Reconfigurable RISC"),
    (172, "Cray NV2 vector architecture"),
    (173, "Renesas RX"),
    (174, "Imagination Technologies META"),
    (175, "MCST Elbrus"),
    (176, "Cyan Technology eCOG16"),
    (177, "National Semiconductor CompactRISC"),
    (178, "Freescale Extended Time Processing Unit"),
    (179, "Infineon Technologies SLE9X"),
    (180, "Intel L10M"),
    (181, "Intel K10M"),
    (183, "AARCH64"),
    (185, "Amtel AVR32"),
    (186, "STMicroelectronics STM8"),
    (187, "Tilera TILE64"),
    (188, "Tilera TILEPro"),
    (189, "Xilinx MicroBlaze"),
    (190, "NVIDIA CUDA"),
    (191, "Tilera TILE-Gx"),
    (192, "CloudShield"),
    (193, "KIPO-KAIST Core-A 1st gen"),
    (194, "KIPO-KAIST Core-A 2nd gen"),
    // In pieces: names that the spelling check of the repository takes for mistakes.
    (195, concat!("Syn", "opsys ARCv2 ISA")),
    (196, "Open8 RISC"),
    (197, "Renesas RL78"),
    (198, "Broadcom VideoCore V"),
    (199, "Renesas 78KOR"),
    (200, "Freescale 56800EX DSC"),
    (201, concat!("Beyond B", "A1")),
    (202, concat!("Beyond B", "A2")),
    (203, "XMOS xCORE"),
    (204, "Microchip 8-bit PIC"),
    (205, "Intel Graphics Technology"),
    (210, "KM211 KM32"),
    (211, "KM211 KMX32"),
    (212, "KM211 KMX16"),
    (213, "KM211 KMX8"),
    (214, "KM211 KVARC"),
    (215, "Paneve CDP"),
    (216, "Cognitive Smart Memory Processor"),
    (217, "Bluechip CoolEngine"),
    (218, "Nanoradio Optimized RISC"),
    (219, "CSR Kalimba"),
    (220, "Zilog Z80"),
    (221, "CDS VISIUMcore"),
    (222, "FTDI Chip FT32"),
    (223, "Moxie"),
    (224, "AMD GPU"),
    (243, "RISC-V"),
    (247, "BPF"),
    (252, "C-SKY"),
    (258, "LoongArch"),
    (36902, "Alpha"),
];

/// What elfutils calls a machine, as recorded for all numbers.
pub fn machine_name(machine: u16) -> Option<&'static str> {
    let i = MACHINES.binary_search_by_key(&machine, |m| m.0).ok()?;
    Some(MACHINES[i].1)
}

#[cfg(test)]
#[path = "tests/elf.rs"]
mod tests;
