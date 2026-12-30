use std::rc::Rc;

use super::*;
use crate::device::tests::{File, writes_of};

const SIZE: u64 = 20 << 20;

/// Quick to open, which is all that matters here
fn quick() -> PbkdfType {
    PbkdfType {
        iterations: 1000,
        flags: CRYPT_PBKDF_NO_BENCHMARK,
        ..Pbkdf::defaults(PbkdfKind::Pbkdf2)
    }
}

fn format(file: &File, key: &[u8]) -> CryptDevice {
    let cd = CryptDevice::init(&file.0).unwrap();
    cd.format_luks2(&Luks2Format {
        cipher: "aes",
        cipher_mode: "xts-plain64",
        uuid: None,
        volume_key: key,
        pbkdf: Some(&quick()),
        sector_size: 512,
        label: Some("label"),
        subsystem: None,
    })
    .unwrap();
    cd
}

fn load(file: &File) -> CryptDevice {
    let cd = CryptDevice::init(&file.0).unwrap();
    cd.load(CRYPT_LUKS2).unwrap();
    cd
}

fn opens(cd: &CryptDevice, slot: c_int, passphrase: &[u8]) -> Result<c_int> {
    cd.activate_by_passphrase(None, slot, passphrase, 0)
}

fn key() -> Vec<u8> {
    (0..64).collect()
}

/// PBKDF2 fills up a key with zeros, so that the digest is the same without those at the end.
#[test]
fn a_key_that_is_too_short() {
    let file = File::new("short", SIZE);
    let mut key = key();
    key[63] = 0;
    let cd = format(&file, &key);
    let short = &key[..63];
    for with_slot in [false, true] {
        if with_slot {
            assert_eq!(cd.keyslot_add_by_volume_key(1, &key, b"one"), Ok(1));
        }
        assert_eq!(cd.activate_by_volume_key(None, &key, 0), Ok(()));
        assert_eq!(cd.activate_by_volume_key(None, short, 0), Err(Errno::EPERM));
        assert_eq!(
            cd.keyslot_add_by_volume_key(0, short, b"two"),
            Err(Errno::EPERM)
        );
    }
    let cd = load(&file);
    assert_eq!(cd.activate_by_volume_key(None, short, 0), Err(Errno::EPERM));
}

/// libcryptsetup takes any passphrase for right here.
#[test]
fn a_digest_that_is_too_short() {
    let file = File::new("md5", SIZE);
    let cd = CryptDevice::init(&file.0).unwrap();
    let pbkdf = PbkdfType {
        hash: c"md5".to_owned(),
        ..quick()
    };
    let key = key();
    let new = NewVolume::new("aes", "xts-plain64", &key);
    cd.format(Some(&pbkdf), &new).unwrap();
    assert_eq!(cd.keyslot_add_by_volume_key(0, &key, b"one"), Ok(0));
    let cd = load(&file);
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"one"), Ok(0));
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"two"), Err(Errno::EPERM));
    assert_eq!(
        cd.activate_by_volume_key(None, &key[1..], 0),
        Err(Errno::EPERM)
    );
}

#[test]
fn slots() {
    let file = File::new("slots", SIZE);
    let cd = format(&file, &key());
    assert_eq!(cd.header_type(), Some(CRYPT_LUKS2));
    assert_eq!((cd.data_offset(), cd.volume_key_size()), (32768, Ok(64)));
    // There is no slot yet, but whoever has formatted it knows the key.
    assert_eq!(
        cd.volume_key_get(CRYPT_ANY_SLOT, b"").unwrap().1[..],
        key()[..]
    );
    assert_eq!(cd.keyslot_add_by_own_volume_key(64, b"one"), Ok(0));
    assert_eq!(cd.keyslot_add_by_volume_key(5, &key(), b"two"), Ok(5));
    assert_eq!(
        cd.keyslot_add_by_volume_key(5, &key(), b"two"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        cd.keyslot_add_by_volume_key(32, &key(), b"two"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        cd.keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &[0; 64], b"x"),
        Err(Errno::EPERM)
    );

    let cd = load(&file);
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"one"), Ok(0));
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"two"), Ok(5));
    assert_eq!(opens(&cd, 0, b"two"), Err(Errno::EPERM));
    assert_eq!(opens(&cd, 1, b"two"), Err(Errno::ENOENT));
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"three"), Err(Errno::EPERM));
    let (slot, found) = cd.volume_key_get(CRYPT_ANY_SLOT, b"two").unwrap();
    assert_eq!((slot, &found[..]), (5, &key()[..]));
    assert_eq!(cd.activate_by_volume_key(None, &key(), 0), Ok(()));
    assert_eq!(
        cd.activate_by_volume_key(None, &[1; 64], 0),
        Err(Errno::EPERM)
    );

    cd.keyslot_destroy(0).unwrap();
    assert_eq!(cd.keyslot_destroy(0), Err(Errno::ENOENT));
    assert_eq!(cd.keyslot_status(5), CRYPT_SLOT_ACTIVE_LAST);
    let cd = load(&file);
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"one"), Err(Errno::EPERM));
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"two"), Ok(5));
}

#[test]
fn tokens() {
    let file = File::new("tokens", SIZE);
    let cd = format(&file, &key());
    cd.keyslot_add_by_own_volume_key(64, b"one").unwrap();
    let token = r#"{"type":"foo","keyslots":["0"],"a":"ä/"}"#;
    assert_eq!(cd.token_json_set(CRYPT_ANY_TOKEN, Some(token)), Ok(0));
    assert_eq!(cd.token_json_set(3, Some(token)), Ok(3));
    let cd = load(&file);
    assert_eq!(cd.token_json_get(3), Ok(token.replace("\\u00e4", "\u{e4}")));
    assert_eq!(cd.token_json_get(1), Err(Errno::EINVAL));
    assert_eq!(
        cd.token_status(0),
        (CRYPT_TOKEN_EXTERNAL_UNKNOWN, Some("foo".to_owned()))
    );
    assert_eq!(cd.token_status(1), (CRYPT_TOKEN_INACTIVE, None));
    assert_eq!(cd.token_status(32), (CRYPT_TOKEN_INVALID, None));
    for bad in [
        "",
        "1",
        "{}",
        r#"{"type":"foo"}"#,
        r#"{"type":"foo","keyslots":["1"]}"#,
        r#"{"type":"luks2-foo","keyslots":[]}"#,
    ] {
        assert_eq!(
            cd.token_json_set(CRYPT_ANY_TOKEN, Some(bad)),
            Err(Errno::EINVAL),
            "{bad}"
        );
    }
    let large = format!(r#"{{"type":"{}","keyslots":[]}}"#, "x".repeat(12000));
    assert_eq!(
        cd.token_json_set(CRYPT_ANY_TOKEN, Some(&large)),
        Err(Errno::ENOSPC)
    );
    assert_eq!(cd.token_json_set(3, None), Ok(3));
    assert_eq!(cd.token_json_set(CRYPT_ANY_TOKEN, None), Err(Errno::EINVAL));
    // SAFETY: nothing here looks at the pointer.
    let r =
        unsafe { cd.activate_by_token(None, CRYPT_ANY_TOKEN, None, None, std::ptr::null_mut(), 0) };
    assert_eq!(r, Err(Errno::ENOENT));
}

/// A power failure after any sector that was written, whatever was being done: there is always a header, the old one or the new one, and with
/// both somebody can open the volume who could before.
#[test]
fn interrupted_anywhere() {
    let file = File::new("interrupted", SIZE);
    let cd = format(&file, &key());
    cd.keyslot_add_by_own_volume_key(64, b"stays").unwrap();
    let add = |cd: &CryptDevice| cd.keyslot_add_by_volume_key(1, &key(), b"goes").map(drop);
    let remove = |cd: &CryptDevice| cd.keyslot_destroy(1);
    let flags =
        |cd: &CryptDevice| cd.set_persistent_activation_flags(CRYPT_ACTIVATE_ALLOW_DISCARDS);
    let text = r#"{"type":"foo","keyslots":["0","1"]}"#;
    let token = |cd: &CryptDevice| cd.token_json_set(0, Some(text)).map(drop);
    let steps: [&dyn Fn(&CryptDevice) -> Result; 4] = [&flags, &add, &token, &remove];
    for (n, step) in steps.iter().enumerate() {
        let cd = load(&file);
        // Otherwise the new slot takes a gigabyte.
        cd.set_pbkdf_type(&quick()).unwrap();
        let device = file.device();
        let end = 1 << 20;
        let mut old = vec![0; end];
        device.read_at(&mut old, 0).unwrap();
        let read = |cd: &CryptDevice| cd.with_luks2(|l| Ok(l.metadata().text())).unwrap();
        let before = read(&cd);
        let (r, writes) = writes_of(|| step(&cd));
        r.unwrap();
        let after = read(&cd);
        let mut new = vec![0; end];
        device.read_at(&mut new, 0).unwrap();

        let crashed = File::new("crashed", SIZE);
        let copy = crashed.device();
        let mut now = old;
        let mut seen = [0; 2];
        for (data, offset) in &writes {
            for (i, sector) in data.chunks(512).enumerate() {
                let at = *offset as usize + 512 * i;
                now[at..at + sector.len()].copy_from_slice(sector);
                // Slots are large, and one state is like the other.
                if at >= 32768 && !i.is_multiple_of(64) {
                    continue;
                }
                copy.write_at(&now, 0).unwrap();
                let cd = load(&crashed);
                let found = read(&cd);
                assert!([&before, &after].contains(&&found), "{n} {at}");
                seen[usize::from(found == after)] += 1;
                assert_eq!(opens(&cd, 0, b"stays"), Ok(0), "{n} {at}");
            }
        }
        assert!(now == new && seen[0] > 0 && seen[1] > 0);
    }
}

#[test]
fn a_backup() {
    let file = File::new("backup-of", SIZE);
    let cd = format(&file, &key());
    cd.keyslot_add_by_own_volume_key(64, b"one").unwrap();
    // As `cryptsetup luksHeaderBackup` makes it
    let backup = File::new("backup", 16 << 20);
    let mut header = vec![0; 16 << 20];
    file.device().read_at(&mut header, 0).unwrap();
    backup.device().write_at(&header, 0).unwrap();
    cd.keyslot_add_by_own_volume_key(64, b"two").unwrap();
    cd.keyslot_destroy(0).unwrap();

    let cd = load(&file);
    cd.header_restore(&backup.0).unwrap();
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"one"), Ok(0));
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"two"), Err(Errno::EPERM));
    // Onto a device that has no header
    let empty = File::new("empty", SIZE);
    let cd = CryptDevice::init(&empty.0).unwrap();
    cd.header_restore(&backup.0).unwrap();
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"one"), Ok(0));

    // One with the data somewhere else
    let other = File::new("other", SIZE);
    let cd = CryptDevice::init(&other.0).unwrap();
    cd.set_data_offset(8192 + 32768).unwrap();
    cd.format_luks2(&Luks2Format {
        cipher: "aes",
        cipher_mode: "xts-plain64",
        uuid: None,
        volume_key: &key(),
        pbkdf: Some(&quick()),
        sector_size: 512,
        label: None,
        subsystem: None,
    })
    .unwrap();
    assert_eq!(cd.header_restore(&backup.0), Err(Errno::EINVAL));
    let nothing = File::new("nothing", 4096);
    assert_eq!(cd.header_restore(&nothing.0), Err(Errno::EINVAL));
}

#[test]
fn plain_volumes() {
    let file = File::new("plain", 1 << 20);
    let cd = CryptDevice::init(&file.0).unwrap();
    cd.format_plain(&PlainParams {
        cipher: "aes",
        cipher_mode: "xts-plain64",
        hash: Some("ripemd160"),
        volume_key_size: 32,
        offset: 8,
        skip: 0,
        sector_size: 0,
    })
    .unwrap();
    assert_eq!(
        (cd.header_type(), cd.data_offset(), cd.uuid()),
        (Some(CRYPT_PLAIN), 8, None)
    );
    assert_eq!(
        (cd.cipher(), cd.cipher_mode()),
        (Some("aes".into()), Some("xts-plain64".into()))
    );
    // libcryptsetup only makes a key if there is a volume to set up.
    assert_eq!(opens(&cd, CRYPT_ANY_SLOT, b"x"), Err(Errno::EINVAL));
    assert_eq!(cd.volume_key_get(CRYPT_ANY_SLOT, b"x").unwrap().1.len(), 32);
    assert_eq!(
        cd.activate_by_volume_key(None, &[0; 31], 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(cd.load(CRYPT_LUKS2), Err(Errno::EINVAL));
    let _: Rc<_> = file.device();
}
