use super::*;
use crate::pe::tests::image;
use fuzz_harness::Target;

fn section(name: &str, data: &[u8]) -> Section {
    Section::new(name, &Contents::Data(data), false).unwrap()
}

fn contents(pe: &Pe, i: usize) -> &[u8] {
    let section = pe.section(i).unwrap();
    pe.section_data(section, Some(section.size()))
}

#[test]
fn adding_sections() {
    let stub = image(&[
        (".text", &[1; 600]),
        (".sbat", b"sbat,1\n"),
        (".data", &[2; 5]),
    ]);
    let mut pe = prepare(Pe::parse(stub).unwrap()).unwrap();
    check(&pe, false).unwrap();
    let name = Path::new("stub");
    for s in [
        section(".linux", b"no kernel"),
        section(".sbat", b"sbat,1\nnew,1\n"),
        section(".dtbauto", b"1"),
        section(".dtbauto", b"2"),
    ] {
        append_section(&mut pe, &s, name, 3).unwrap();
    }
    let too_large = section(".sbat", &[b'x'; 513]);
    let e = append_section(&mut pe, &too_large, name, 3).unwrap_err();
    assert_eq!(
        e.to_string(),
        "PEError: Not enough space in existing section .sbat to append new data (need 513, have 512)"
    );

    let pe = Pe::parse(pe.write().unwrap()).unwrap();
    let names: Vec<_> = pe.sections().map(|s| s.name().unwrap()).collect();
    assert_eq!(
        names,
        [".text", ".sbat", ".data", ".linux", ".dtbauto", ".dtbauto"]
    );
    assert_eq!(contents(&pe, 1), b"sbat,1\nnew,1\n");
    assert_eq!(contents(&pe, 2), [2; 5]);
    assert_eq!(contents(&pe, 3), b"no kernel");
    assert_eq!(contents(&pe, 5), b"2");
    let last = pe.last_section().unwrap();
    assert_eq!((last.virtual_address, last.size_of_raw_data), (0x6000, 512));
}

/// Upstream would write four gigabytes of zeros.
#[test]
fn alignment() {
    let mut stub = image(&[(".text", &[1; 600])]);
    stub[88 + 36..][..4].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    let e = prepare(Pe::parse(stub).unwrap()).err().unwrap();
    assert_eq!(
        e.to_string(),
        "PEError: FileAlignment is 0x80000000, which is not allowed"
    );
}

#[test]
#[ignore = "takes time"]
fn fuzz_ukify_stub() {
    let sections = [section(".cmdline", b"a b"), section(".sbat", b"sbat,1\n")];
    Target::without_corpus("fuzz-ukify-stub")
        .seeds([
            image(&[(".text", &[1; 600]), (".sbat", b"sbat,1\n\0"), (".x", b"y")]),
            image(&[
                (".text", &[1; 600]),
                (".pcrsig", b"{\"sha256\": [{\"pol\": \"x\"}]}   "),
            ]),
        ])
        .run(|data| {
            let Ok(mut pe) = Pe::parse(data.to_vec()).and_then(prepare) else {
                return;
            };
            let _ = check(&pe, false);
            let count = pe.section_count();
            for section in &sections {
                if append_section(&mut pe, section, Path::new("stub"), count).is_err() {
                    return;
                }
            }
            let _ = attach_signatures(
                &mut pe,
                "{\"sha256\": [{\"pol\": \"x\", \"sig\": \"abc\"}]}",
            );
            if let Ok(image) = pe.write() {
                let _ = Pe::parse(image);
            }
        });
}
