use std::rc::Rc;

use aes::Aes256;
use ccm::Ccm;
use ccm::aead::{AeadInOut, KeyInit};
use ccm::consts::{U12, U16};

use super::*;

const MIB: u64 = 1 << 20;
const COPIES: [u64; 3] = [2 * MIB, 4 * MIB, 6 * MIB];
const HEADER: (u64, u64) = (3 * MIB, 8192);

fn guid_bytes(first: u8) -> [u8; 16] {
    let mut b = [7; 16];
    b[0] = first;
    b
}

fn wrap(key: &[u8], nonce: u8, plain: &[u8]) -> Vec<u8> {
    let c = Ccm::<Aes256, U16, U12>::new_from_slice(key).unwrap();
    let (nonce, mut data) = ([nonce; NONCE], plain.to_vec());
    let tag = c
        .encrypt_inout_detached((&nonce).into(), &[], (&mut data[..]).into())
        .unwrap();
    [&nonce[..], &tag, &data].concat()
}

/// A key with the header that it has when it is encrypted
fn key_data(key: &[u8]) -> Vec<u8> {
    let mut b = vec![0; KEY_HEADER];
    b[..2].copy_from_slice(&((KEY_HEADER + key.len()) as u16).to_le_bytes());
    b.extend_from_slice(key);
    b
}

fn entry(kind: u16, value: u16, body: &[u8]) -> Vec<u8> {
    let size = (ENTRY_HEADER + body.len()) as u16;
    let head = [size, kind, value, 1].map(u16::to_le_bytes).concat();
    [&head[..], body].concat()
}

fn vmk(first: u8, protection: u16, parts: &[Vec<u8>]) -> Vec<u8> {
    let head = [&guid_bytes(first)[..], &[0; 10], &protection.to_le_bytes()].concat();
    entry(ENTRY_VMK, 8, &[head, parts.concat()].concat())
}

/// The volume master key, and what it is protected with
const MASTER: [u8; 32] = [0x4d; 32];
const KEY: [u8; 32] = [0x4b; 32];

fn clear_vmk() -> Vec<u8> {
    let clear = [9u8; 32];
    vmk(
        1,
        0,
        &[
            entry(ENTRY_PROPERTY, VALUE_KEY, &[&[0; 4][..], &clear].concat()),
            entry(
                ENTRY_PROPERTY,
                VALUE_ENCRYPTED_KEY,
                &wrap(&clear, 1, &key_data(&MASTER)),
            ),
        ],
    )
}

fn passphrase_vmk(protection: u16, initial: &[u8]) -> Vec<u8> {
    let salt = [5; 16];
    let stretched = stretch(initial, &salt).unwrap();
    vmk(
        2,
        protection,
        &[
            entry(ENTRY_PROPERTY, VALUE_STRING, b"n\0a\0m\0e\0\0\0"),
            entry(
                ENTRY_PROPERTY,
                VALUE_STRETCH_KEY,
                &[&[0; 4][..], &salt].concat(),
            ),
            entry(
                ENTRY_PROPERTY,
                VALUE_ENCRYPTED_KEY,
                &wrap(&stretched, 2, &key_data(&MASTER)),
            ),
        ],
    )
}

/// A volume of 16 MiB with these keys
fn image(name: &str, vmks: &[Vec<u8>]) -> std::path::PathBuf {
    let mut entries = vmks.concat();
    entries.extend(entry(
        ENTRY_FVEK,
        VALUE_ENCRYPTED_KEY,
        &wrap(&MASTER, 3, &key_data(&KEY)),
    ));
    let place = [HEADER.0.to_le_bytes(), HEADER.1.to_le_bytes()].concat();
    entries.extend(entry(ENTRY_VOLUME_HEADER, 0xf, &place));
    let mut b = vec![0u8; HEADERS];
    b[..8].copy_from_slice(b"-FVE-FS-");
    b[10] = 2;
    b[12] = 4;
    b[14] = 4;
    b[16..24].copy_from_slice(&(16 * MIB).to_le_bytes());
    for (i, c) in COPIES.iter().enumerate() {
        b[32 + 8 * i..40 + 8 * i].copy_from_slice(&c.to_le_bytes());
    }
    b[64..68].copy_from_slice(&((48 + entries.len()) as u32).to_le_bytes());
    b[80..96].copy_from_slice(&guid_bytes(0xaa));
    b[100..102].copy_from_slice(&0x8004u16.to_le_bytes());
    b.extend(entries);
    b.resize(b.len().next_multiple_of(16), 0);
    let size = (b.len() / 16) as u16;
    b[8..10].copy_from_slice(&size.to_le_bytes());

    let mut hash = [44u16, 0, 1, 1, 0x2005, 0].map(u16::to_le_bytes).concat();
    hash.extend(Hash::Sha256.digest(&[&b]));
    let mut v = [VALIDATION as u16, 2].map(u16::to_le_bytes).concat();
    v.extend(crc32(&b).to_le_bytes());
    v.extend([80u16, 0, 5, 1].map(u16::to_le_bytes).concat());
    v.extend(wrap(&MASTER, 4, &hash));
    b.extend(v);

    let mut boot = vec![0u8; 512];
    boot[..11].copy_from_slice(b"\xeb\x58\x90-FVE-FS-");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[160..176].copy_from_slice(&[
        0x3b, 0xd6, 0x67, 0x49, 0x29, 0x2e, 0xd8, 0x4a, 0x83, 0x99, 0xf6, 0xa3, 0x39, 0xe3, 0xd0,
        0x01,
    ]);
    for (i, c) in COPIES.iter().enumerate() {
        boot[176 + 8 * i..184 + 8 * i].copy_from_slice(&c.to_le_bytes());
    }
    let mut all = vec![0u8; 16 * MIB as usize];
    all[..512].copy_from_slice(&boot);
    for c in COPIES {
        all[c as usize..][..b.len()].copy_from_slice(&b);
    }
    let path = std::env::temp_dir().join(format!("test-bitlk-{name}-{}", std::process::id()));
    std::fs::write(&path, all).unwrap();
    path
}

fn device(path: &std::path::Path) -> Rc<Device> {
    Device::new(path.to_str().unwrap()).unwrap()
}

#[test]
fn a_volume_whose_protection_is_suspended() {
    let path = image("clear", &[clear_vmk()]);
    let v = Bitlk::load(&device(&path)).unwrap();
    assert_eq!(
        (v.cipher.to_string().as_str(), v.key_size),
        ("aes-xts-plain64", 32)
    );
    assert_eq!(v.guid, "070707aa-0707-0707-0707-070707070707");
    assert_eq!(v.volume_key(b"").unwrap()[..], KEY[..]);
    assert_eq!(v.volume_key(b"whatever").unwrap()[..], KEY[..]);
    v.check_activation().unwrap();

    // Damage: one copy, then two. The third one is as good.
    let good = std::fs::read(&path).unwrap();
    let mut b = good.clone();
    for c in &COPIES[..2] {
        b[*c as usize + 120] ^= 1;
        std::fs::write(&path, &b).unwrap();
        assert!(Bitlk::load(&device(&path)).is_ok());
    }
    b[COPIES[2] as usize + 120] ^= 1;
    std::fs::write(&path, &b).unwrap();
    assert_eq!(Bitlk::load(&device(&path)).err(), Some(Errno::EINVAL));

    // With a checksum that is right, but not by somebody who has the key.
    let mut b = good;
    for c in COPIES.map(|c| c as usize) {
        let size = usize::from(le16(&b, c + 8).unwrap()) * 16;
        b[c + 104] ^= 1;
        let crc = crc32(&b[c..c + size]);
        b[c + size + 4..c + size + 8].copy_from_slice(&crc.to_le_bytes());
    }
    std::fs::write(&path, &b).unwrap();
    let v = Bitlk::load(&device(&path)).unwrap();
    assert_eq!(v.volume_key(b"").err(), Some(Errno::EINVAL));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn passphrases() {
    let once = Hash::Sha256.digest(&[&utf16(b"secret")]);
    let initial = Hash::Sha256.digest(&[&once]);
    let path = image("pass", &[passphrase_vmk(0x2000, &initial)]);
    let v = Bitlk::load(&device(&path)).unwrap();
    assert_eq!(v.volume_key(b"secret").unwrap()[..], KEY[..]);
    assert_eq!(v.volume_key(b"wrong").err(), Some(Errno::EPERM));
    assert_eq!(v.volume_key(b"").err(), Some(Errno::EPERM));
    std::fs::remove_file(path).unwrap();
}

/// Nothing that is on the disk may make us panic, whatever it is.
#[test]
fn damaged_entries() {
    let path = image("damaged", &[clear_vmk()]);
    let good = std::fs::read(&path).unwrap();
    let c = COPIES[0] as usize;
    let size = usize::from(le16(&good, c + 8).unwrap()) * 16;
    let mut opened = 0;
    for at in 0..size {
        for value in [0, 1, 0x7f, 0xff] {
            let mut b = good[..c + size + VALIDATION].to_vec();
            b[c + at] = value;
            let crc = crc32(&b[c..c + size]);
            b[c + size + 4..c + size + 8].copy_from_slice(&crc.to_le_bytes());
            std::fs::write(&path, &b).unwrap();
            if let Ok(v) = Bitlk::load(&device(&path))
                && v.volume_key(b"").is_ok()
            {
                assert_eq!(b[c + at], good[c + at], "{at}");
                opened += 1;
            }
        }
    }
    assert!(opened > 0);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn recovery_keys() {
    let key = b"042647-302313-590458-071500-554323-116567-412181-516978";
    let parts = [
        42647u32, 302_313, 590_458, 71500, 554_323, 116_567, 412_181, 516_978,
    ];
    let expected: Vec<u8> = parts
        .iter()
        .flat_map(|p| ((p / 11) as u16).to_le_bytes())
        .collect();
    assert_eq!(recovery_key(key).unwrap()[..], expected[..]);
    assert_eq!(
        recovery_key(&[&key[..], b"\n"].concat()).unwrap()[..],
        expected[..]
    );
    for bad in [
        &b""[..],
        b"-------",
        b"042648-302313-590458-071500-554323-116567-412181-516978",
        b"042647-302313-590458-071500-554323-116567-412181",
        b"042647-302313-590458-071500-554323-116567-412181-516978-000000",
        b"042647 302313 590458 071500 554323 116567 412181 516978",
        b"-42647-302313-590458-071500-554323-116567-412181-516978",
        // 720896 is 65536 times 11.
        b"720896-302313-590458-071500-554323-116567-412181-516978",
    ] {
        assert!(
            recovery_key(bad).is_none(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn passphrases_as_utf16() {
    assert_eq!(utf16(b"ab")[..], *b"a\0b\0");
    assert_eq!(
        utf16("£𝄞".as_bytes())[..],
        [0xa3, 0, 0x34, 0xd8, 0x1e, 0xdd]
    );
    assert_eq!(utf16(b"a\0b")[..], *b"a\0");
    assert_eq!(utf16(b"a\xffb").len(), 6);
}

#[test]
fn entries_that_do_not_fit() {
    assert!(entries(&[]).unwrap().is_empty());
    assert!(entries(&[0; 20]).unwrap().is_empty());
    assert_eq!(entries(&entry(1, 2, b"abc")).unwrap()[0].body(), b"abc");
    assert!(entries(&[5, 0, 0, 0, 0, 0, 0]).is_err());
    assert!(entries(&[9, 0, 0, 0, 0, 0, 0, 0]).is_err());
    assert_eq!(entries(&[6, 0, 0, 0, 0, 0]).unwrap()[0].body(), b"");
}

#[test]
fn where_the_pieces_are() {
    let path = image("pieces", &[clear_vmk()]);
    let mut v = Bitlk::load(&device(&path)).unwrap();
    std::fs::remove_file(path).unwrap();
    let show = |v: &Bitlk, size| {
        v.segments(size).map(|all| {
            let show = |s: Segment| match s.from {
                Some(from) => format!("{}+{}@{from}", s.start, s.size),
                None => format!("{}+{}", s.start, s.size),
            };
            all.into_iter().map(show).collect::<Vec<_>>().join(" ")
        })
    };
    assert_eq!(
        show(&v, 32768).unwrap(),
        "0+16@6144 16+4080@16 4096+128 4224+1920@4224 6144+16 6160+2032@6160 8192+128 8320+3968@8320 12288+128 12416+20352@12416"
    );
    // Too small, or with nothing behind the last piece
    assert!(show(&v, 12000).is_err());
    assert!(show(&v, 12416).is_err());
    for (offsets, header) in [
        ([0, 4 * MIB, 6 * MIB], HEADER),
        ([2 * MIB, 2 * MIB, 6 * MIB], HEADER),
        ([2 * MIB, 4 * MIB, u64::MAX], HEADER),
        (COPIES, (4 * MIB, 8192)),
        (COPIES, (3 * MIB, 0)),
        (COPIES, (u64::MAX, u64::MAX)),
    ] {
        (v.metadata_offsets, v.volume_header) = (offsets, header);
        assert_eq!(
            show(&v, 32768),
            Err(Errno::EINVAL),
            "{offsets:?} {header:?}"
        );
    }
}
