use super::*;

/// A structure of `length` bytes with these strings.
fn structure(kind: u8, length: u8, fields: &[(usize, u8)], strings: &[&str]) -> Vec<u8> {
    let mut s = vec![0; length.into()];
    s[..2].copy_from_slice(&[kind, length]);
    for (at, value) in fields {
        s[*at] = *value;
    }
    for string in strings {
        s.extend(string.bytes());
        s.push(0);
    }
    s.extend(if strings.is_empty() {
        &[0, 0][..]
    } else {
        &[0]
    });
    s
}

pub fn table() -> Vec<u8> {
    [
        structure(0, 24, &[(19, 1 << 4)], &["Vendor"]),
        structure(
            1,
            27,
            &[(4, 1), (5, 2), (25, 3), (26, 9)],
            &["Maker", "Name", "SKU"],
        ),
        structure(3, 13, &[], &[]),
        structure(2, 15, &[(4, 2), (5, 0)], &["x", "Board maker"]),
        structure(11, 5, &[(4, 3)], &["a=1", "b=2", "a=3"]),
        structure(127, 4, &[], &[]),
        structure(1, 27, &[(4, 1)], &["behind the end"]),
    ]
    .concat()
}

/// The type, the length, bytes at some offsets, and the strings.
type Structure<'a> = (u8, u8, &'a [(usize, u8)], &'a [&'a str]);

pub fn structures(all: &[Structure]) -> Vec<u8> {
    all.iter()
        .flat_map(|(kind, length, fields, strings)| structure(*kind, *length, fields, strings))
        .collect()
}

#[test]
fn raw() {
    let info = raw_info(&table()[..]).manufacturer.map(<[u8]>::to_vec);
    assert_eq!(info.as_deref(), Some(&b"Maker"[..]));
    let t = table();
    assert_eq!(
        raw_info(&t),
        RawSmbiosInfo {
            manufacturer: Some(b"Maker"),
            product_name: Some(b"Name"),
            product_sku: Some(b"SKU"),
            family: None,
            baseboard_product: None,
            baseboard_manufacturer: Some(b"Board maker"),
        }
    );
    assert!(in_hypervisor(&t), "bit 4");
    assert_eq!(raw_info(&[]), RawSmbiosInfo::default());
}

#[test]
fn oem_strings() {
    let t = table();
    let first = find_oem_string(&t, b"a=", None).unwrap();
    assert_eq!(first, b"1");
    let second = find_oem_string(&t, b"a=", Some(first)).unwrap();
    assert_eq!(second, b"3");
    assert_eq!(find_oem_string(&t, b"a=", Some(second)), None);
    assert_eq!(find_oem_string(&t, b"c=", None), None);
    // One without a NUL does not count.
    let cut = &t[..t.len() - structure(127, 4, &[], &[]).len()];
    let end = cut.windows(3).position(|w| w == b"a=3").unwrap() + 3;
    assert_eq!(find_oem_string(&t[..end], b"a=3", None), None);
    assert_eq!(find_oem_string(&t[..=end], b"a=3", None), Some(&b""[..]));
}

#[test]
fn walk() {
    let t = table();
    let mut kinds = Vec::new();
    foreach(&t, |s| {
        kinds.push((s.kind(), s.bytes().len()));
        true
    });
    assert_eq!(kinds, [(0, 32), (1, 43), (3, 15), (2, 30), (11, 18)]);
    let mut n = 0;
    foreach(&t, |_| {
        n += 1;
        n < 2
    });
    assert_eq!(n, 2);
    // Cut anywhere, and with every length
    for i in 0..t.len() {
        foreach(&t[..i], |_| true);
        let _ = (raw_info(&t[..i]), find_oem_string(&t[..i], b"a=", None));
        for value in [0, 1, 3, 4, 255] {
            let mut bad = t.clone();
            bad[i] = value;
            foreach(&bad, |_| true);
            let _ = (raw_info(&bad), find_oem_string(&bad, b"a=", None));
        }
    }
}
