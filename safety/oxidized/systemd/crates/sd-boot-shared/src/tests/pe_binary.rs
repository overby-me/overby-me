//! `src/test/test-pe-binary.c`, without the part about `uki_hash()`

use super::*;
use std::io::{Seek, Write};
use std::os::fd::AsFd;

const SECTION_TABLE_OFFSET: usize = 0x148;
const FIRST_DATA: u32 = (SECTION_TABLE_OFFSET + SECTION_HEADER_SIZE) as u32;

pub(crate) fn section(
    name: &str,
    virtual_size: u32,
    size_of_raw_data: u32,
    pointer_to_raw_data: u32,
) -> SectionHeader {
    let mut padded = [0; 8];
    padded[..name.len()].copy_from_slice(name.as_bytes());
    SectionHeader {
        name: padded,
        virtual_size,
        virtual_address: 0,
        size_of_raw_data,
        pointer_to_raw_data,
    }
}

fn file_with(contents: &[u8]) -> std::fs::File {
    let fd = sd_basic::memfd_util::memfd_new(Some("test-pe-binary")).unwrap();
    let mut f = std::fs::File::from(fd);
    f.write_all(contents).unwrap();
    f.rewind().unwrap();
    f
}

/// As large as the sections need if `file_size` is 0.
fn build_pe_file(specs: &[SectionHeader], file_size: usize) -> std::fs::File {
    let base = SECTION_TABLE_OFFSET + specs.len() * SECTION_HEADER_SIZE;
    let ends = specs.iter().filter(|s| s.size_of_raw_data > 0);
    let needed = ends
        .map(|s| s.pointer_to_raw_data as usize + s.size_of_raw_data as usize)
        .fold(base, usize::max);
    let mut buf = vec![0; if file_size > 0 { file_size } else { needed }];

    buf[..2].copy_from_slice(b"MZ");
    buf[0x3c] = 0x40;
    buf[0x40..0x44].copy_from_slice(b"PE\0\0");
    buf[0x44..0x46].copy_from_slice(&[0x64, 0x86]);
    buf[0x46..0x48].copy_from_slice(&(specs.len() as u16).to_le_bytes());
    buf[0x54] = 0xf0;
    buf[0x56] = 0x22;
    buf[0x58..0x5a].copy_from_slice(&[0x0b, 0x02]);
    buf[0x9c] = 0x0a;
    buf[0xc4] = 0x10;
    for (i, s) in specs.iter().enumerate() {
        let sh = &mut buf[SECTION_TABLE_OFFSET + i * SECTION_HEADER_SIZE..];
        sh[..8].copy_from_slice(&s.name);
        for (at, value) in [
            (8, s.virtual_size),
            (12, s.virtual_address),
            (16, s.size_of_raw_data),
            (20, s.pointer_to_raw_data),
        ] {
            sh[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    file_with(&buf)
}

fn load(specs: &[SectionHeader], file_size: usize) -> Result<usize> {
    pe_load_headers_and_sections(build_pe_file(specs, file_size).as_fd()).map(|(_, s)| s.len())
}

#[test]
fn pe_load_headers_optional_header_too_small() {
    let mut buf = [0; 64 + 24 + 2];
    buf[..2].copy_from_slice(b"MZ");
    buf[0x3c] = 64;
    buf[64..68].copy_from_slice(b"PE\0\0");
    buf[64 + 20] = 2;
    buf[88..90].copy_from_slice(&[0x0b, 0x02]);
    assert_eq!(
        pe_load_headers(file_with(&buf).as_fd()).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn pe_load_sections_bounds() {
    let s = section(".initrd", 16, 16, FIRST_DATA);
    let end = FIRST_DATA as usize + 16;
    assert_eq!(load(&[s.clone()], 4096), Ok(1));
    assert_eq!(load(&[s.clone()], end), Ok(1));
    assert_eq!(load(&[s], end - 1), Err(Errno::EBADMSG));

    assert_eq!(
        load(&[section(".initrd", 16, 16, 0x1000_0000)], 4096),
        Err(Errno::EBADMSG)
    );
    // Without data the pointer means nothing.
    assert_eq!(load(&[section(".initrd", 0x100, 0, u32::MAX)], 0), Ok(1));
    assert_eq!(load(&[section(".initrd", 0x40, 0, 0)], 0), Ok(1));
    assert_eq!(
        load(
            &[section(".initrd", u32::MAX, 0x8000_0001, 0x8000_0000)],
            4096
        ),
        Err(Errno::EBADMSG)
    );
    assert_eq!(load(&[], 0), Ok(0));
}

#[test]
fn pe_load_sections_multi() {
    let base = (SECTION_TABLE_OFFSET + 3 * SECTION_HEADER_SIZE) as u32;
    let mut specs = [
        section(".linux", 16, 16, base),
        section(".initrd", 8, 8, base + 16),
        section(".cmdline", 0, 0, 0),
    ];
    assert_eq!(load(&specs, 0), Ok(3));
    specs[2] = section(".cmdline", 32, 32, 0x4000_0000);
    assert_eq!(load(&specs, 4096), Err(Errno::EBADMSG));
}

#[test]
fn pe_read_section_data_reads_raw_data_only() {
    let base = (SECTION_TABLE_OFFSET + 2 * SECTION_HEADER_SIZE) as u32;
    let specs = [
        section(".cmdline", 32, 16, base),
        section(".uname", 8, 16, base + 16),
    ];
    let mut f = build_pe_file(&specs, 0);
    f.seek(std::io::SeekFrom::Start(base.into())).unwrap();
    f.write_all(b"0123456789abcdefABCDEFGHIJKLMNOP").unwrap();

    let (_, sections) = pe_load_headers_and_sections(f.as_fd()).unwrap();
    let read = |i: usize, max| pe_read_section_data(f.as_fd(), &sections[i], max);
    assert_eq!(read(0, usize::MAX).unwrap(), b"0123456789abcdef");
    assert_eq!(read(1, usize::MAX).unwrap(), b"ABCDEFGH");
    assert_eq!(read(0, 15), Err(Errno::EBADMSG));
}

#[test]
fn text_ends_with_padding() {
    let specs = [section(".cmdline", 8, 8, FIRST_DATA)];
    let read = |contents: &[u8]| {
        let mut f = build_pe_file(&specs, 0);
        f.seek(std::io::SeekFrom::Start(FIRST_DATA.into())).unwrap();
        f.write_all(contents).unwrap();
        let (_, sections) = pe_load_headers_and_sections(f.as_fd()).unwrap();
        pe_read_section_text(f.as_fd(), &sections[0], usize::MAX)
    };
    assert_eq!(read(b"abcdefgh").as_deref(), Ok("abcdefgh"));
    assert_eq!(read(b"abc\0\0\0\0\0").as_deref(), Ok("abc"));
    assert_eq!(read(b"abc\0def\0"), Err(Errno::EBADMSG));
}
