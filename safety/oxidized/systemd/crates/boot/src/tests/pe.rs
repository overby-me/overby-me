use super::*;

const PE_OFFSET: usize = 128;
const TABLE_OFFSET: usize = PE_OFFSET + PE_HEADER_SIZE;

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// An image as it is in memory. Each section has 256 bytes, of which its contents are the first.
fn image(sections: &[(&str, &[u8])]) -> Vec<u8> {
    let first = TABLE_OFFSET + sections.len() * SECTION_HEADER_SIZE;
    let mut b = vec![0; first + sections.len() * 256];
    let size = b.len() as u32;
    put(&mut b, 0, b"MZ");
    put(&mut b, 60, &(PE_OFFSET as u32).to_le_bytes());
    put(&mut b, PE_OFFSET, b"PE\0\0");
    put(&mut b, PE_OFFSET + 4, &TARGET_MACHINE_TYPE.to_le_bytes());
    put(
        &mut b,
        PE_OFFSET + 6,
        &(sections.len() as u16).to_le_bytes(),
    );
    put(
        &mut b,
        PE_OFFSET + 20,
        &(OPTIONAL_HEADER_SIZE as u16).to_le_bytes(),
    );
    let optional = PE_OFFSET + OPTIONAL_HEADER_OFFSET;
    put(&mut b, optional, &OPTHDR64_MAGIC.to_le_bytes());
    put(&mut b, optional + 16, &0x100u32.to_le_bytes());
    put(&mut b, optional + 32, &4096u32.to_le_bytes());
    put(&mut b, optional + 44, &6u16.to_le_bytes());
    put(&mut b, optional + 56, &size.to_le_bytes());
    put(
        &mut b,
        optional + 70,
        &IMAGE_DLLCHARACTERISTICS_NX_COMPAT.to_le_bytes(),
    );
    put(&mut b, optional + 108, &16u32.to_le_bytes());
    for (i, (name, data)) in sections.iter().enumerate() {
        let (header, at) = (TABLE_OFFSET + i * SECTION_HEADER_SIZE, first + i * 256);
        put(&mut b, header, name.as_bytes());
        for (field, value) in [(8, data.len()), (12, at), (16, 256), (20, at)] {
            put(&mut b, header + field, &(value as u32).to_le_bytes());
        }
        put(&mut b, at, data);
    }
    b
}

pub fn uki() -> Vec<u8> {
    image(&[
        (".text", b"code"),
        (".osrel", b"base"),
        (".cmdline", b"base options"),
        (".cmdline", b"second one"),
        (".profile", b"0"),
        (".cmdline", b"options 0"),
        (".profile", b"1"),
        (".osrel", b"os 1"),
        (".profile", b"2"),
    ])
}

/// The contents of .osrel, .cmdline, .profile and .linux in a profile on top of the base.
fn contents(image: &[u8], profile: Option<u32>) -> Result<Vec<Option<String>>> {
    let (table, size) = pe_section_table_from_base(image)?;
    let names = [".osrel", ".cmdline", ".profile", ".linux"];
    let mut v = [PeSectionVector::default(); 4];
    pe_locate_profile_sections(&table, &names, None, Some(image), size, &mut v)?;
    if profile.is_some() {
        pe_locate_profile_sections(&table, &names, profile, Some(image), size, &mut v)?;
    }
    let text = |d: &[u8]| String::from_utf8(d.to_vec()).unwrap();
    Ok(v.iter().map(|v| v.data(image).map(text)).collect())
}

#[test]
fn profiles() {
    let image = uki();
    let check = |profile, expected: [Option<&str>; 4]| {
        let found = contents(&image, profile).unwrap();
        assert_eq!(found, expected.map(|e| e.map(String::from)));
    };
    check(None, [Some("base"), Some("base options"), None, None]);
    check(Some(0), [Some("base"), Some("options 0"), Some("0"), None]);
    check(
        Some(1),
        [Some("os 1"), Some("base options"), Some("1"), None],
    );
    check(
        Some(2),
        [Some("base"), Some("base options"), Some("2"), None],
    );
    assert_eq!(contents(&image, Some(3)), Err(EFI_NOT_FOUND));

    let v = pe_memory_locate_sections(&image, &[".profile", ".none"]).unwrap();
    assert_eq!(v[0].data(&image), Some(&b"0"[..]));
    assert!(!v[1].is_set(), "not there");
}

#[test]
fn names() {
    for (name, other, expected) in [
        (*b".text\0\0\0", ".text", true),
        (*b".text\0\0\0", ".tex", false),
        (*b".text\0\0\0", ".text1", false),
        (*b".cmdline", ".cmdline", true),
        // The rest cannot be in a header.
        (*b".cmdline", ".cmdline-more", true),
        (*b".profile", ".profil", false),
        ([0; 8], "", true),
    ] {
        assert_eq!(pe_section_name_equal(&name, other), expected, "{other}");
    }
}

#[test]
fn bad_sections() {
    let good = uki();
    // The first .cmdline is ignored if it is not inside of the image or overflows, then the second one counts.
    let header = TABLE_OFFSET + 2 * SECTION_HEADER_SIZE;
    for (field, value) in [
        (8, good.len() as u32),
        (8, u32::MAX),
        (12, good.len() as u32),
        (12, u32::MAX),
    ] {
        let mut bad = good.clone();
        put(&mut bad, header + field, &value.to_le_bytes());
        assert_eq!(
            contents(&bad, None).unwrap()[1].as_deref(),
            Some("second one")
        );
    }
    // Files are padded, memory is not.
    let (table, size) = pe_section_table_from_base(&good).unwrap();
    let mut v = [PeSectionVector::default()];
    pe_locate_profile_sections(&table, &[".cmdline"], None, None, size, &mut v).unwrap();
    assert_eq!((v[0].file_size, v[0].memory_size), (12, 12));
}

#[test]
fn bad_headers() {
    let good = uki();
    let end = TABLE_OFFSET + 9 * SECTION_HEADER_SIZE;
    for n in 0..end {
        assert_eq!(contents(&good[..n], None), Err(EFI_LOAD_ERROR), "{n}");
    }
    assert!(
        contents(&good[..end], None).is_ok(),
        "all headers are there"
    );
    let optional = PE_OFFSET + OPTIONAL_HEADER_OFFSET;
    for (at, bytes) in [
        (0, &b"ZM"[..]),
        (60, &32u32.to_le_bytes()),
        (60, &u32::MAX.to_le_bytes()),
        (PE_OFFSET, b"PX"),
        (PE_OFFSET + 4, &1u16.to_le_bytes()),
        (PE_OFFSET + 6, &0u16.to_le_bytes()),
        (PE_OFFSET + 6, &u16::MAX.to_le_bytes()),
        // Not enough room for the relocations, and fewer directories than that
        (PE_OFFSET + 20, &159u16.to_le_bytes()),
        (optional + 108, &5u32.to_le_bytes()),
        (optional, &0u16.to_le_bytes()),
    ] {
        let mut bad = good.clone();
        put(&mut bad, at, bytes);
        assert_eq!(contents(&bad, None), Err(EFI_LOAD_ERROR), "{at}");
        assert_eq!(
            pe_kernel_info(&bad).is_ok(),
            at == PE_OFFSET + 6 && bytes == [255, 255]
        );
    }
    // Every byte of the headers
    for i in 0..end {
        for x in [1, 0x80, 0xff] {
            let mut bad = good.clone();
            bad[i] ^= x;
            for profile in [None, Some(0), Some(7)] {
                let _ = contents(&bad, profile);
            }
            let _ = (pe_kernel_info(&bad), pe_kernel_check_no_relocation(&bad));
        }
    }
}

#[test]
fn kernel() {
    let good = image(&[(".text", b"")]);
    let optional = PE_OFFSET + OPTIONAL_HEADER_OFFSET;
    let expected = PeKernelInfo {
        entry_point: 0x100,
        compat_entry_point: 0,
        size_in_memory: good.len(),
        section_alignment: 4096,
    };
    assert_eq!(pe_kernel_info(&good), Ok(expected));
    assert!(pe_kernel_check_nx_compat(&good), "NX");
    assert_eq!(pe_kernel_check_no_relocation(&good), Ok(()));

    let with = |at: usize, value: u32, n: usize| {
        let mut bad = good.clone();
        put(&mut bad, optional + at, &value.to_le_bytes()[..n]);
        bad
    };
    assert_eq!(pe_kernel_info(&with(44, 0, 2)), Err(EFI_UNSUPPORTED));
    let beyond = with(16, good.len() as u32, 4);
    assert_eq!(pe_kernel_info(&beyond), Err(EFI_LOAD_ERROR));
    let odd = pe_kernel_info(&with(32, 3, 4)).unwrap();
    assert_eq!(odd.section_alignment, 4096);
    let relocations = with(112 + 5 * 8 + 4, 1, 4);
    let r = pe_kernel_check_no_relocation(&relocations);
    assert_eq!(r, Err(EFI_LOAD_ERROR));
    assert!(!pe_kernel_check_nx_compat(&with(70, 0, 2)), "no NX");
}

/// Only 32 bit firmware has kernels for another machine. The function is the same for all.
#[test]
fn compatibility() {
    let record = |kind: u8, size: u8, machine: u16, entry: u32| {
        let mut r = vec![kind, size];
        r.extend(machine.to_le_bytes());
        r.extend(entry.to_le_bytes());
        r.resize(size.into(), 0);
        r
    };
    let run = |compat: &[u8]| {
        let image = image(&[(".compat", compat)]);
        let pe = pe_headers_from_base(&image, true).unwrap();
        get_compatibility_entry_address(&image, &pe)
    };
    let ours = record(1, 8, TARGET_MACHINE_TYPE, 0x234);
    assert_eq!(run(&ours), Some(0x234));
    let others = [
        record(1, 8, 1, 1),
        record(2, 11, TARGET_MACHINE_TYPE, 2),
        ours,
    ];
    assert_eq!(run(&others.concat()), Some(0x234));
    assert_eq!(run(&record(0, 8, TARGET_MACHINE_TYPE, 1)), None);
    assert_eq!(run(&record(1, 200, TARGET_MACHINE_TYPE, 1)[..8]), None);
    assert_eq!(run(&[1, 0, 0, 0, 0, 0, 0, 0]), None);
}
