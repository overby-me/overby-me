use super::*;

/// Name, mode, inode and contents of each record, up to the trailer. Fails if the archive is bad.
fn unpack(archive: &[u8]) -> Vec<(String, u32, u32, Vec<u8>)> {
    let mut records = Vec::new();
    let mut at = 0;
    loop {
        let header = &archive[at..at + 110];
        assert_eq!(&header[..6], b"070701");
        let field = |i: usize| {
            let digits = std::str::from_utf8(&header[6 + 8 * i..][..8]).unwrap();
            u32::from_str_radix(digits, 16).unwrap()
        };
        for zero in [2, 3, 5, 7, 8, 9, 10, 12] {
            assert_eq!(field(zero), 0);
        }
        assert_eq!(field(4), 1);
        let (size, name_size) = (field(6) as usize, field(11) as usize);
        let name = &archive[at + 110..][..name_size];
        assert_eq!(name.iter().position(|b| *b == 0), Some(name_size - 1));
        let data = at + (110 + name_size).next_multiple_of(4);
        let name = String::from_utf8(name[..name_size - 1].to_vec()).unwrap();
        at = data + size.next_multiple_of(4);
        if name == "TRAILER!!!" {
            assert_eq!(at, archive.len());
            return records;
        }
        records.push((
            name,
            field(1),
            field(0),
            archive[data..data + size].to_vec(),
        ));
    }
}

fn pack(target: &CpioTarget, files: &[(&CStr16, &[u8])]) -> Vec<u8> {
    let (mut inode, mut buffer) = (1, Vec::new());
    pack_cpio_prefix(target, &mut inode, &mut buffer).unwrap();
    for (name, contents) in files {
        pack_cpio_one(name, contents, target, &mut inode, &mut buffer).unwrap();
    }
    pack_cpio_trailer(&mut buffer);
    buffer
}

#[test]
fn archive() {
    let files: [(&CStr16, &[u8]); 3] = [
        (u!("a"), b"12345"),
        (u!("bb.cred"), b""),
        (u!("c c"), b"1234"),
    ];
    let records = unpack(&pack(&cpio_target_credentials, &files));
    let expected = [
        (".extra", 0o40555, 1, &b""[..]),
        (".extra/credentials", 0o40500, 2, b""),
        (".extra/credentials/a", 0o100400, 3, b"12345"),
        (".extra/credentials/bb.cred", 0o100400, 4, b""),
        (".extra/credentials/c c", 0o100400, 5, b"1234"),
    ];
    assert_eq!(
        records,
        expected.map(|(name, mode, inode, data)| (name.into(), mode, inode, data.to_vec()))
    );
}

/// The sizes of names and contents go through every remainder of the padding.
#[test]
fn padding() {
    for n in 0..9 {
        let name = CString16::from_units(&[u16::from(b'n'); 9][..=n]);
        let data = [b'd'; 9];
        let records = unpack(&pack(&cpio_target_meta, &[(&name, &data[..n])]));
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].0, format!(".extra/{name}"));
        assert_eq!(records[1].3, &data[..n]);
    }
}

#[test]
fn limits() {
    let (mut inode, mut buffer) = (u32::MAX, Vec::new());
    let target = &cpio_target_meta;
    let r = pack_cpio_one(u!("a"), b"", target, &mut inode, &mut buffer);
    assert_eq!(r, Err(EFI_OUT_OF_RESOURCES));
    let r = pack_cpio_prefix(target, &mut inode, &mut buffer);
    assert_eq!(r, Err(EFI_OUT_OF_RESOURCES));
    let r = pack_cpio_one(u!("ä"), b"", target, &mut 1, &mut buffer);
    assert_eq!(r, Err(EFI_INVALID_PARAMETER));
    assert!(buffer.is_empty(), "nothing of a file that failed");
}
