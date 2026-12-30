use super::*;

#[test]
fn versions() {
    for (text, expected) in [
        ("6.8.1-rc3+ (me@host) #1 SMP", Some("6.8.1-rc3+")),
        ("6.8.1-RC3 (me@host) #1", None),
        ("6.8 (a b) #1", None),
        ("6.8 () #1", None),
        ("6.8 (x)", None),
        (" (x) #1", None),
    ] {
        assert_eq!(parse_version(text), expected, "{text}");
    }
    let find = |text: &[u8]| find_version(text).map(|v| v.to_vec());
    assert_eq!(
        find(b"xLinux version x Linux version 6.0.8-300.fc37 (mockbuild@x)"),
        Some(b"6.0.8-300.fc37".to_vec())
    );
    assert_eq!(find(b"Linux version 6.0.8\n(x)"), None);
    assert_eq!(find(b"Linux version 6. (x)"), None);
}

#[test]
fn notes() {
    const NOTES: &str = "\nDisplaying notes found in: .notes
  Owner                Data size \tDescription
  Xen                  0x00000006\tUnknown note type: (0x00000006)
   description data: 6c 69 6e 75 78 00 
  Linux                0x00000004\tfunc
   description data: 01 02 03 04 
  Linux                0x00000006\tOPEN
   description data: 36 2e 38 2e 31 00 
  Linux                0x00000001\tOPEN
   description data: 00 
";
    assert_eq!(parse_notes(NOTES).as_deref(), Some("6.8.1"));
    assert_eq!(parse_notes(&NOTES.replace("OPEN\n", "OPEN \n")), None);
    assert_eq!(parse_notes(""), None);
}

/// Upstream loses the first eight bytes of these.
#[test]
fn whole_kernels() {
    let image = b"MZ and something that is no PE file".to_vec();
    assert_eq!(maybe_decompress(image.clone()).unwrap(), image);
}

#[test]
fn damaged_kernels() {
    let zboot = |start: i32, size: i32| {
        let mut image = b"MZ\0\0zimg".to_vec();
        image.extend(start.to_le_bytes());
        image.extend(size.to_le_bytes());
        image.resize(24, 0);
        image.extend(b"gzip\0\0rest");
        maybe_decompress(image).map_err(|e| e.kind)
    };
    assert_eq!(zboot(-1, 5), Err(Kind::Value));
    assert_eq!(zboot(30, -2), Err(Kind::Value));
    assert_eq!(zboot(30, -1), Err(Kind::Other));
    assert_eq!(zboot(i32::MAX, i32::MAX), Err(Kind::Other));
    assert_eq!(
        maybe_decompress(b"MZ\0\0zimg".to_vec()).unwrap_err().kind,
        Kind::Other
    );
    assert_eq!(
        maybe_decompress(b"abcdef".to_vec())
            .unwrap_err()
            .to_string(),
        "NotImplementedError: unknown file format (starts with b'abcd')"
    );
}
