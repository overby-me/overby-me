use super::*;

/// A device tree whose root has these properties.
fn dtb(properties: &[(&str, &[u8])]) -> Vec<u32> {
    let (mut strings, mut structure) = (Vec::new(), vec![FDT_BEGIN_NODE, 0, FDT_NOP]);
    for (name, value) in properties {
        structure.extend([FDT_PROP, value.len() as u32, strings.len() as u32]);
        strings.extend(name.bytes());
        strings.push(0);
        let mut value = value.to_vec();
        value.resize(value.len().next_multiple_of(4), 0);
        structure.extend(words(&value));
    }
    structure.extend([2, 9]);
    let struct_size = structure.len() as u32 * 4;
    let strings_size = strings.len() as u32;
    let total = FDT_HEADER_SIZE as u32 + struct_size + strings_size;
    let mut blob = vec![
        FDT_MAGIC,
        total,
        FDT_HEADER_SIZE as u32,
        FDT_HEADER_SIZE as u32 + struct_size,
        0,
        17,
        16,
        0,
        strings_size,
        struct_size,
    ];
    blob.extend(structure);
    strings.resize(strings.len().next_multiple_of(4), 0);
    blob.extend(words(&strings));
    blob
}

/// As bytes
pub fn blob(properties: &[(&str, &[u8])]) -> Vec<u8> {
    as_bytes(&bytes(&dtb(properties))).to_vec()
}

/// In words, so that it is aligned.
fn bytes(words: &[u32]) -> Vec<u32> {
    words.iter().map(|w| w.to_be()).collect()
}

fn as_bytes(words: &[u32]) -> &[u8] {
    // SAFETY: the same memory.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

#[test]
fn compatible() {
    let blob = bytes(&dtb(&[
        ("model", b"x\0"),
        ("compatible", b"first\0second\0"),
    ]));
    let good = as_bytes(&blob);
    assert_eq!(devicetree_get_compatible(good), Some(&b"first"[..]));
    assert_eq!(devicetree_match_by_compatible(good, b"first"), Ok(()));
    let r = devicetree_match_by_compatible(good, b"second");
    assert_eq!(r, Err(EFI_NOT_FOUND));
    for n in 0..good.len() {
        let r = devicetree_match_by_compatible(&good[..n], b"first");
        assert!(r.is_ok() || r == Err(EFI_INVALID_PARAMETER), "{n}");
        // The padding of the strings is not part of it.
        assert_eq!(
            r.is_ok(),
            n >= good.len() - 3
                && n as u32 >= dtb(&[("model", b"x\0"), ("compatible", b"first\0second\0")])[1]
        );
    }
    let r = devicetree_match_by_compatible(&good[1..], b"first");
    assert_eq!(r, Err(EFI_INVALID_PARAMETER));
}

#[test]
fn bad_trees() {
    let missing = bytes(&dtb(&[("model", b"x\0")]));
    assert_eq!(devicetree_get_compatible(as_bytes(&missing)), None);
    for value in [&b""[..], b"no NUL"] {
        let blob = bytes(&dtb(&[("compatible", value)]));
        assert_eq!(devicetree_get_compatible(as_bytes(&blob)), None);
    }
    // Every word of it with numbers that go wrong somewhere
    let good = dtb(&[("model", b"x\0"), ("compatible", b"first\0")]);
    for i in 0..good.len() {
        for value in [
            0,
            1,
            3,
            4,
            41,
            0x7fff_ffff,
            0x8000_0000,
            u32::MAX,
            u32::MAX - 3,
        ] {
            let mut bad = good.clone();
            bad[i] = value;
            let _ = devicetree_get_compatible(as_bytes(&bytes(&bad)));
        }
    }
}
