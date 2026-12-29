use super::*;
use crate::build::{ElfSpec, Format, LARGE, SMALL, SectionSpec};
use crate::section::{Budget, Data, section_data};

const FORMATS: [Format; 4] = [
    SMALL,
    LARGE,
    Format {
        is_64: false,
        is_big_endian: true,
    },
    Format {
        is_64: true,
        is_big_endian: true,
    },
];

fn example(format: Format) -> ElfSpec {
    let mut spec = ElfSpec::new(format, ET_DYN);
    let id = format.note("GNU", 3, &[1, 2, 3, 4, 5]);
    spec.segments = vec![
        (PT_LOAD, 0x1000, b"some text".to_vec(), 0x2000),
        (
            PT_NOTE,
            0x3000,
            [format.note("Go", 4, b"x"), id].concat(),
            0,
        ),
    ];
    spec.sections = vec![
        SectionSpec {
            name: ".text",
            kind: 1,
            flags: SHF_ALLOC,
            address: 0x1000,
            data: b"some text".to_vec(),
            ..SectionSpec::default()
        },
        SectionSpec {
            name: ".bss",
            kind: SHT_NOBITS,
            link: 1,
            entry_size: 7,
            ..SectionSpec::default()
        },
    ];
    spec
}

#[test]
fn all_formats() {
    for format in FORMATS {
        let file = example(format).build();
        let elf = Elf::parse(&file).unwrap();
        assert_eq!((elf.is_64, elf.kind), (format.is_64, ET_DYN), "{format:?}");
        let segments: Vec<_> = elf.segments().collect();
        assert_eq!(segments.len(), 2);
        let first = segments[0];
        assert_eq!(
            (first.address, first.file_size, first.memory_size),
            (0x1000, 9, 0x2000)
        );
        assert_eq!(
            elf.bytes(first.offset, first.file_size),
            Some(&b"some text"[..])
        );

        let text = elf.section_by_name(".text").unwrap();
        assert_eq!(
            (text.kind, text.flags, text.address),
            (1, SHF_ALLOC, 0x1000)
        );
        assert_eq!(elf.section_bytes(&text), Some(&b"some text"[..]));
        let bss = elf.section_by_name(".bss").unwrap();
        assert_eq!((bss.link, bss.entry_size), (1, 7));
        assert_eq!(elf.section_bytes(&bss), None);
        assert!(elf.section_by_name(".data").is_none());
        assert_eq!(elf.sections().count(), 4);
        assert_eq!(elf.build_id(), Some(&[1, 2, 3, 4, 5][..]));
    }
}

/// Go has a segment for its own note only, and a section for that of the linker.
#[test]
fn build_id_of_a_section() {
    let mut spec = example(LARGE);
    let notes = spec.segments.pop().unwrap().2;
    assert_eq!(Elf::parse(&spec.build()).unwrap().build_id(), None);
    spec.sections.push(SectionSpec {
        name: ".note.gnu.build-id",
        kind: 7,
        data: notes,
        ..SectionSpec::default()
    });
    assert_eq!(
        Elf::parse(&spec.build()).unwrap().build_id(),
        Some(&[1, 2, 3, 4, 5][..])
    );
}

/// gABI, "ELF Header": 0xffff segments, and 0 sections, are in the first section header.
#[test]
fn extended_numbering() {
    let mut file = example(LARGE).build();
    let sections = u64::from_le_bytes(file[40..48].try_into().unwrap()) as usize;
    let count = u64::from_le_bytes(file[60..68].try_into().unwrap()) as u16;
    assert_eq!(count, 4);
    file[56..58].fill(0xff);
    file[60..62].fill(0);
    file[62..64].fill(0xff);
    file[sections + 32] = 4;
    file[sections + 40] = 3;
    file[sections + 44] = 2;
    let elf = Elf::parse(&file).unwrap();
    assert_eq!((elf.segments().count(), elf.sections().count()), (2, 4));
    assert!(elf.section_by_name(".text").is_some());
}

#[test]
fn notes_one_after_the_other() {
    let find = |bytes: &[u8]| -> Vec<_> {
        notes(RunTimeEndian::Little, bytes)
            .map(|note| (note.kind, note.name.to_vec(), note.desc.to_vec()))
            .collect()
    };
    let one = LARGE.note("abc", 7, b"12345");
    let two = LARGE.note("", 8, b"");
    let both = [&one[..], &two].concat();
    assert_eq!(
        find(&both),
        [
            (7, b"abc".to_vec(), b"12345".to_vec()),
            (8, Vec::new(), Vec::new())
        ]
    );
    // The padding at the end may be missing, but nothing else.
    assert_eq!(find(&one[..one.len() - 3]).len(), 1);
    for end in 0..one.len() - 3 {
        assert_eq!(find(&one[..end]).len(), 0, "{end}");
    }
    // Sizes that nobody can add up.
    assert_eq!(find(&[0xff; 64]).len(), 0);
}

#[test]
fn damaged_files() {
    for format in FORMATS {
        let file = example(format).build();
        for at in 0..file.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut file = file.clone();
                file[at] = value;
                if let Some(elf) = Elf::parse(&file) {
                    elf.build_id();
                    elf.section_by_name(".text")
                        .map(|section| elf.section_bytes(&section));
                }
            }
            if let Some(elf) = Elf::parse(&file[..at]) {
                elf.build_id();
                elf.section_by_name(".text");
            }
        }
    }
}

#[test]
fn compressed_sections() {
    // By zlib.compress() of Python.
    const ZLIB: &[u8] = &[
        0x78, 0x9c, 0x4b, 0x4c, 0x84, 0x81, 0x24, 0x38, 0x00, 0x00, 0x4f, 0xdd, 0x07, 0x9f,
    ];
    let text = b"aaaaaaaaaabbbbbbbbbb";
    let zstd = sd_compress::compress_blob(sd_compress::Compression::Zstd, text, 100, 3).unwrap();
    let section = |name, flags, data| SectionSpec {
        name,
        kind: 1,
        flags,
        data,
        ..SectionSpec::default()
    };
    for format in FORMATS {
        let header = |kind, size| {
            let rest = if format.is_64 {
                format.half(0)
            } else {
                Vec::new()
            };
            [format.half(kind), rest, format.words(&[size, 1])].concat()
        };
        let old = [&b"ZLIB"[..], &20u64.to_be_bytes(), ZLIB].concat();
        let mut spec = ElfSpec::new(format, ET_DYN);
        spec.sections = vec![
            section(".plain", 0, text.to_vec()),
            section(".zlib", SHF_COMPRESSED, [&header(1, 20)[..], ZLIB].concat()),
            section(
                ".zstd",
                SHF_COMPRESSED,
                [&header(2, 20)[..], &zstd].concat(),
            ),
            section(".zold", 0, old),
            section(
                ".large",
                SHF_COMPRESSED,
                [&header(1, 1 << 40)[..], ZLIB].concat(),
            ),
            section(
                ".other",
                SHF_COMPRESSED,
                [&header(3, 20)[..], ZLIB].concat(),
            ),
        ];
        let file = spec.build();
        let elf = Elf::parse(&file).unwrap();
        let read = |name| {
            section_data(&elf, name, &Budget::default()).map(|data: Data| data.bytes(&elf).to_vec())
        };
        for name in [".plain", ".zlib", ".zstd", ".old"] {
            assert_eq!(read(name), Some(text.to_vec()), "{name} {format:?}");
        }
        for name in [".large", ".other", ".missing"] {
            assert_eq!(read(name), None, "{name} {format:?}");
        }
    }
}

#[test]
fn names_of_machines() {
    assert!(MACHINES.is_sorted_by_key(|machine| machine.0));
    assert_eq!(machine_name(EM_X86_64), Some("AMD x86-64"));
    assert_eq!(machine_name(EM_AARCH64), Some("AARCH64"));
    assert_eq!(machine_name(0xffff), None);
}
