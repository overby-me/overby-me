use super::*;
use fuzz_harness::Target;

/// `test_round_up()` of upstream
#[test]
fn rounding() {
    for (x, expected) in [(0, 0), (4095, 4096), (4096, 4096), (4097, 8192)] {
        assert_eq!(round_up(x, 4096).unwrap(), expected);
    }
    assert!(round_up(1, 0).is_err());
    assert!(round_up(u64::MAX, 4096).is_err());
}

/// An image with these sections: the name, and what is in them
pub(crate) fn image(sections: &[(&str, &[u8])]) -> Vec<u8> {
    let mut data = b"MZ".to_vec();
    data.resize(60, 0);
    data.extend(64u32.to_le_bytes());
    data.extend(b"PE\0\0");
    data.extend(0x8664u16.to_le_bytes());
    data.extend((sections.len() as u16).to_le_bytes());
    data.extend([0; 12]);
    data.extend((112u16 + 16 * 8).to_le_bytes());
    data.extend(0x22u16.to_le_bytes());
    let mut header = [0; 112 + 16 * 8];
    header[..2].copy_from_slice(&PE32_PLUS.to_le_bytes());
    for (at, value) in [
        (16, 0x1000),
        (32, 0x1000),
        (36, 0x200),
        (60, 0x400),
        (108, 16),
    ] {
        header[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
    }
    data.extend(header);
    let mut contents = Vec::new();
    for (i, (name, content)) in sections.iter().enumerate() {
        let mut section = Section::new(0, name);
        section.virtual_size = content.len() as u64;
        section.virtual_address = 0x1000 * (i as u64 + 1);
        section.pointer_to_raw_data = 0x400 + contents.len() as u64;
        contents.extend_from_slice(content);
        contents.resize(contents.len().next_multiple_of(0x200), 0);
        section.size_of_raw_data = 0x400 + contents.len() as u64 - section.pointer_to_raw_data;
        section.characteristics = SCN_MEM_READ;
        data.extend(section.pack().unwrap());
    }
    data.resize(0x400, 0);
    data.append(&mut contents);
    data
}

#[test]
fn sections() {
    let data = image(&[(".text", &[1; 600]), (".sbat", b"sbat,1\n\0")]);
    let pe = Pe::parse(data.clone()).unwrap();
    assert!(pe.warnings.is_empty(), "{:?}", pe.warnings);
    let names: Vec<_> = pe.sections().map(|s| s.name().unwrap()).collect();
    assert_eq!(names, [".text", ".sbat"]);
    let sbat = pe.section(1).unwrap();
    assert_eq!(pe.section_data(sbat, Some(sbat.size())), b"sbat,1\n\0");
    assert_eq!(pe.section_data(sbat, None).len(), 512);
    // Nothing has changed, so neither has the file.
    assert_eq!(pe.write().unwrap(), data);
}

#[test]
fn signatures() {
    let unsigned = image(&[(".text", &[1; 600])]);
    let directory = 88 + 112 + 4 * 8;
    for (address, size, signed) in [(0x800u32, 8u32, true), (0, 8, false), (0x800, 0, false)] {
        let mut data = unsigned.clone();
        data[directory..][..4].copy_from_slice(&address.to_le_bytes());
        data[directory + 4..][..4].copy_from_slice(&size.to_le_bytes());
        assert_eq!(Pe::parse(data).unwrap().is_signed(), signed);
    }
    assert!(!Pe::parse(unsigned.clone()).unwrap().is_signed());
    // Four directories only, so there is no place for signatures
    let mut data = unsigned;
    data[88 + 108] = 4;
    data[directory] = 8;
    data[directory + 4] = 8;
    assert!(!Pe::parse(data).unwrap().is_signed());
}

/// pefile fills up what is missing at the end of the optional header, which then becomes part of the file.
#[test]
fn short_header() {
    let mut data = image(&[]);
    data.truncate(88 + 80);
    let pe = Pe::parse(data).unwrap();
    assert!(
        pe.warnings[0].starts_with("Corrupt header \"IMAGE_OPTIONAL_HEADER\" at file offset 88.")
    );
    assert_eq!(pe.write().unwrap().len(), 88 + 112);
}

/// Images come from whoever has made a profile or a kernel.
#[test]
#[ignore = "takes time"]
fn fuzz_ukify_pe() {
    Target::without_corpus("fuzz-ukify-pe")
        .seeds([
            image(&[(".text", &[1; 600]), (".sbat", b"sbat,1\n\0")]),
            image(&[(".profile", b"ID=x"), (".cmdline", b"a b")]),
        ])
        .run(|data| {
            let Ok(pe) = Pe::parse(data.to_vec()) else {
                return;
            };
            for section in pe.sections() {
                let _ = section.name();
                let size = section.size();
                assert!(pe.section_data(section, Some(size)).len() as u64 <= size);
                let _ = pe.section_data(section, None);
            }
            let _ = pe.security_directory();
            // Only headers are written, so the file cannot grow by more than these.
            let before = data.len();
            assert!(pe.write().unwrap().len() <= before + 200);
        });
}
